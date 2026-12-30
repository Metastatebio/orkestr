use super::*;
use crate::ledger::task_wait_label::current_wait;
use sqlx::Row;

const THREAD_LIMIT: i64 = 4;

pub(in crate::ledger) async fn thread(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    now: i64,
) -> Result<WorkDependencies> {
    let sources = SOURCES.replace("/* CURRENT_WAIT */", current_wait!());
    let with = format!("WITH {sources}");
    let counts = format!("{with} SELECT count(*), coalesce(max(blocking),0) FROM candidates");
    let (total, blocking): (i64, bool) = sqlx::query_as(&counts)
        .bind(owner)
        .bind(conversation)
        .bind(now)
        .fetch_one(&mut *c)
        .await
        .map_err(unavailable)?;
    let selection = format!(
        "{with} SELECT * FROM candidates
        ORDER BY blocking DESC, rank, subject_kind, subject_id, id, sort_key LIMIT ?4"
    );
    let rows = sqlx::query(&selection)
        .bind(owner)
        .bind(conversation)
        .bind(now)
        .bind(THREAD_LIMIT)
        .fetch_all(&mut *c)
        .await
        .map_err(unavailable)?;
    let mut projected = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(dependency) = decode(c, owner, &row).await? {
            projected.push(dependency);
        }
    }
    Ok(WorkDependencies {
        blockers: if blocking {
            BlockerKnowledge::Waiting
        } else {
            BlockerKnowledge::Unknown
        },
        rows: projected,
        total: total as u64,
        rows_truncated: total > THREAD_LIMIT,
        ..WorkDependencies::default()
    })
}

// Owner-scoped sources of one thread.
const SOURCES: &str = r#"subjects(kind,id) AS (
 SELECT 'task',id FROM ledger_tasks WHERE owner_id=?1 AND conversation_id=?2
   AND lifecycle IN ('active','planned')
 UNION ALL
 SELECT 'goal',id FROM ledger_goals WHERE owner_id=?1 AND conversation_id=?2
   AND json_extract(state,'$.status') NOT IN ('done','failed')
),
m2_edges AS (
 SELECT w.*, (/* CURRENT_WAIT */) AS current
 FROM ledger_dependencies w JOIN subjects s ON s.kind='task' AND s.id=w.task_id
 WHERE w.owner_id=?1
),
m2 AS (
 SELECT 'task' AS subject_kind,d.task_id AS subject_id,d.id,d.description AS condition,
   d.state AS state,d.satisfied_reason AS reason,1 AS blocking,
   'm2' AS source,0 AS rank,0 AS sort_key,up.conversation_id AS actor_id,
   NULL AS aux,NULL AS marker,NULL AS other
 FROM m2_edges d
 LEFT JOIN ledger_tasks up ON up.owner_id=d.owner_id AND up.id=d.upstream_task_id
 WHERE d.owner_id=?1 AND (d.upstream_task_id IS NULL OR up.id IS NOT NULL)
   AND d.state='waiting' AND d.current
),
requests AS (
 SELECT s.kind,s.id,r.id,r.question,
   r.state,r.after_answer,
   r.blocking=1,
   'request',1,0,NULL,r.answer_response_id,r.blocking,NULL
 FROM subjects s JOIN ledger_requests r ON s.kind='task' AND r.task_id=s.id AND r.owner_id=?1
 WHERE r.state IN ('open','response_received')
   AND (r.expires_ms IS NULL OR r.expires_ms>?3)
 UNION ALL
 SELECT 'goal',p.goal_id,r.id,r.question,
   r.state,r.after_answer,
   1,
   'request',1,0,NULL,r.answer_response_id,r.blocking,NULL
 FROM subjects s JOIN ledger_goal_proposals p ON s.kind='goal' AND p.goal_id=s.id
 JOIN ledger_requests r ON r.owner_id=?1 AND r.id=p.request_id
 WHERE r.state IN ('open','response_received')
   AND (r.expires_ms IS NULL OR r.expires_ms>?3)
 UNION ALL
 SELECT 'thread',r.conversation_id,r.id,r.question,r.state,r.after_answer,r.blocking,
    'request',1,0,NULL,r.answer_response_id,r.blocking,NULL
 FROM ledger_requests r
 WHERE r.owner_id=?1 AND r.conversation_id=?2
   AND r.task_id IS NULL AND r.state IN ('open','response_received')
   AND (r.expires_ms IS NULL OR r.expires_ms>?3)
   AND NOT EXISTS(SELECT 1 FROM ledger_goal_proposals p WHERE p.request_id=r.id)
),
field_subjects AS (
 SELECT 'task' AS kind,s.id,f.fields FROM subjects s JOIN ledger_work_fields f
   ON f.owner_id=?1 AND f.task_id=s.id WHERE s.kind='task'
 UNION ALL
 SELECT 'goal',s.id,f.fields FROM subjects s JOIN ledger_work_fields f
   ON f.owner_id=?1 AND f.goal_id=s.id WHERE s.kind='goal'
),
conditions AS (
 SELECT f.kind,f.id,f.id,json_extract(CASE WHEN j.type='object' THEN j.value END,'$.condition'),
    'waiting',json_extract(CASE WHEN j.type='object' THEN j.value END,'$.reason'),1,'recorded',2,j.key,NULL,
    j.value,NULL,NULL
 FROM field_subjects f JOIN json_each(CASE WHEN json_valid(f.fields) THEN f.fields END,'$.wait.conditions') j
 WHERE j.type='object' AND json_type(CASE WHEN j.type='object' THEN j.value END,'$.condition')='text'
 UNION ALL
 SELECT 'goal',s.id,s.id,CASE WHEN j.type='object' THEN json_extract(j.value,'$.text') ELSE j.value END,
    'reported','Reported in goal state',0,'recorded',3,j.key,NULL,NULL,NULL,NULL
 FROM subjects s JOIN ledger_goals g ON s.kind='goal' AND g.id=s.id AND g.owner_id=?1
 JOIN json_each(g.state,'$.blockers') j
 UNION ALL
 SELECT f.kind,f.id,f.id,CASE WHEN j.type='object' THEN json_extract(j.value,'$.text') ELSE j.value END,
    'reported','Reported in task state',0,'recorded',3,j.key,NULL,NULL,NULL,NULL
 FROM field_subjects f JOIN json_each(CASE WHEN json_valid(f.fields) THEN f.fields END,'$.blockers') j
 WHERE j.type IN ('object','text')
),
holds AS (
 SELECT 'task',c.task_id,c.id,'Continuation held',c.state,c.hold,1,'continuation',3,0,
   NULL,c.message_id,0,NULL
 FROM subjects s JOIN ledger_continuations c ON s.kind='task' AND c.task_id=s.id
 WHERE c.owner_id=?1 AND c.state='held' AND c.hold IS NOT NULL
 UNION ALL
 SELECT 'task',d.task_id,d.id,'System continuation deferred',d.state,d.deferral,1,
   'continuation',3,0,NULL,d.message_id,1,NULL
 FROM subjects s JOIN ledger_system_continuations d ON s.kind='task' AND d.task_id=s.id
 WHERE d.owner_id=?1 AND d.state='scheduled' AND d.deferral IS NOT NULL
),
candidates AS (
 SELECT * FROM m2 UNION ALL SELECT * FROM requests UNION ALL SELECT * FROM holds
 UNION ALL SELECT * FROM conditions
)"#;

async fn decode(
    c: &mut Conn,
    owner: &str,
    row: &sqlx::sqlite::SqliteRow,
) -> Result<Option<WorkDependency>> {
    let get = |col| row.try_get::<String, _>(col).map_err(unavailable);
    let optional = |col| row.try_get::<Option<String>, _>(col).map_err(unavailable);
    let uuid = |value: &str| Uuid::parse_str(value).map_err(unavailable);
    let Ok(subject_id) = Uuid::parse_str(&get("subject_id")?) else {
        return Ok(None);
    };
    let subject = match get("subject_kind")?.as_str() {
        "task" => DependencySubject::Task {
            id: LedgerTaskId(subject_id),
        },
        "goal" => DependencySubject::Goal {
            id: LedgerGoalId(subject_id),
        },
        "thread" => DependencySubject::Thread {
            id: ConversationId(subject_id),
        },
        _ => return Err(ResourceError::Unavailable),
    };
    let mut actor = optional("actor_id")?
        .as_deref()
        .map(uuid)
        .transpose()?
        .map_or(ResponsibleParty::Unknown, |id| ResponsibleParty::Thread {
            conversation_id: ConversationId(id),
        });
    let mut evidence = Vec::new();
    let mut state = get("state")?;
    let mut reason = optional("reason")?;
    let source = match get("source")?.as_str() {
        "m2" => {
            let dependency =
                sqlx::query("SELECT * FROM ledger_dependencies WHERE owner_id=? AND id=?")
                    .bind(owner)
                    .bind(get("id")?)
                    .fetch_one(&mut *c)
                    .await
                    .map_err(unavailable)?;
            WorkDependencySource::M2 {
                dependency: Box::new(rows::dependency(&dependency)?),
            }
        }
        "request" => {
            actor = ResponsibleParty::Owner;
            WorkDependencySource::Request {
                id: LedgerRequestId(uuid(&get("id")?)?),
                blocking: row.try_get("marker").map_err(unavailable)?,
                response_id: optional("aux")?
                    .as_deref()
                    .map(uuid)
                    .transpose()?
                    .map(LedgerResponseId),
            }
        }
        "continuation" => WorkDependencySource::Continuation {
            id: LedgerContinuationId(uuid(&get("id")?)?),
            system: row.try_get("marker").map_err(unavailable)?,
        },
        "recorded" => {
            if let Some(raw) = optional("aux")? {
                let Ok(condition) = serde_json::from_str::<RecordedCondition>(&raw) else {
                    return Ok(None);
                };
                actor = condition.actor;
                for id in condition.evidence_ids {
                    evidence.extend(dependency_evidence(c, owner, &subject, id).await?);
                }
            }
            WorkDependencySource::Recorded
        }
        _ => return Err(ResourceError::Unavailable),
    };
    Ok(Some(WorkDependency {
        subject,
        condition: get("condition")?,
        reason,
        state,
        actor,
        inferred: false,
        evidence,
        source,
    }))
}

async fn dependency_evidence(
    c: &mut Conn,
    owner: &str,
    subject: &DependencySubject,
    id: Uuid,
) -> Result<Option<EvidenceRef>> {
    let subject = match *subject {
        DependencySubject::Task { id } => WorkSubject::Task { id },
        DependencySubject::Goal { id } => WorkSubject::Goal { id },
        DependencySubject::Thread { .. } => return Err(ResourceError::Unavailable),
    };
    reads::summary_evidence(c, owner, subject, id).await
}
