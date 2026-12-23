use super::*;
use crate::conversation_resources::{now_ms, tests_settings::Case};
use orkestr_v2_contracts::SidebarKey;

/// One accepted answer of `role` at `sequence`, for the input event `input`.
async fn accept(
    case: &Case,
    chat: &ConversationId,
    (sequence, role, text): (i64, &str, &str),
    input: &str,
) {
    let run = run(case, chat, (sequence, role, "succeeded"), input).await;
    let (owner, chat) = (case.owner.to_string(), chat.to_string());
    let mut conn = case.store.pool.acquire().await.unwrap();
    sqlx::raw_sql("PRAGMA foreign_keys=OFF")
        .execute(&mut *conn)
        .await
        .unwrap();
    let event = Uuid::new_v4().to_string();
    let observation = format!("observation-{run}");
    for (sql, values) in [
        (
            "INSERT INTO events(id,owner_id,conversation_id,sequence,kind,schema_version) VALUES(?1,?2,?3,CAST(?4 AS INTEGER),'execution_accepted',9)",
            [&event, &owner, &chat, &sequence.to_string()],
        ),
        (
            "INSERT INTO production_observations(event_id,run_id,run_sequence,semantic_digest,kind,lease_generation,dispatch_fence,receipt_state) VALUES(?1,?2,1,?3||?4,'progress',1,1,'running')",
            [&observation, &run, &observation, &chat],
        ),
        (
            "INSERT INTO production_payloads(id,event_id,owner_id,conversation_id,run_id,text) VALUES('payload-'||?1,?1,?2,?3,substr(?1,13),?4)",
            [&observation, &owner, &chat, &text.to_owned()],
        ),
        (
            "INSERT INTO production_acceptances(run_id,owner_id,conversation_id,completion_event_id,event_id,request_key,requested_revision,receipt_revision) VALUES(?1,?2,?3,'done-'||?1,?4,?1,0,1)",
            [&run, &owner, &chat, &event],
        ),
    ] {
        let mut query = sqlx::query(sql);
        for value in values {
            query = query.bind(value);
        }
        query.execute(&mut *conn).await.unwrap();
    }
    sqlx::query("UPDATE conversations SET sequence=max(sequence,?) WHERE id=?")
        .bind(sequence)
        .bind(&chat)
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::raw_sql("PRAGMA foreign_keys=ON")
        .execute(&mut *conn)
        .await
        .unwrap();
}

/// A run of `role` in `state` for the input event `input`.
async fn run(
    case: &Case,
    chat: &ConversationId,
    (sequence, role, state): (i64, &str, &str),
    input: &str,
) -> String {
    let id = format!("{role}-{sequence}-{}", Uuid::new_v4().simple());
    let mut conn = case.store.pool.acquire().await.unwrap();
    sqlx::raw_sql("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO production_runs(id,context_id,incarnation_id,owner_id,conversation_id,session_id,native_session_id,
           provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,request_key,input_digest,
           lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state,role)
         VALUES(?1,'x','x',?2,?3,?1,'x','codex',1,'x',?4,?5,0,?1,'x',1,1,1,1,?6,'reserved',?7)",
    )
    .bind(&id)
    .bind(case.owner.to_string())
    .bind(chat.to_string())
    .bind(input)
    .bind(sequence)
    .bind(state)
    .bind(role)
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::raw_sql("PRAGMA ignore_check_constraints=OFF; PRAGMA foreign_keys=ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    id
}

async fn newest(case: &Case, chat: &ConversationId, after: i64) -> Option<i64> {
    match case
        .store
        .push_new_answer(&case.owner, chat, after)
        .await
        .unwrap()
    {
        NewAnswer::Finished {
            sequence,
            accepted_ms,
        } => {
            assert!((now_ms() - accepted_ms).abs() < 60_000);
            Some(sequence)
        }
        NewAnswer::None => None,
        NewAnswer::Unfinished => Some(-1),
    }
}

#[tokio::test]
async fn only_visible_owner_facing_answers_count() {
    let case = Case::new().await;
    let chat = case.conversation("synthetic-answers").await;
    assert_eq!(newest(&case, &chat, 0).await, None);
    accept(&case, &chat, (2, "deep", "The answer"), "input-1").await;
    assert_eq!(newest(&case, &chat, 0).await, Some(2));
    assert_eq!(newest(&case, &chat, 2).await, None, "already looked at");
    accept(&case, &chat, (3, "deep", " NO_REPLY\n"), "input-2").await;
    accept(&case, &chat, (4, "worker", "A worker result"), "input-2").await;
    assert_eq!(newest(&case, &chat, 2).await, None);
    assert_eq!(newest(&case, &chat, 0).await, Some(2));
    case.finish().await;
}

#[tokio::test]
async fn a_fast_reply_is_the_answer_only_once_the_deep_turn_is_over() {
    let case = Case::new().await;
    let chat = case.conversation("synthetic-fast").await;
    accept(&case, &chat, (2, "fast", "Looking into it"), "input-1").await;
    let deep = run(&case, &chat, (1, "deep", "running"), "input-1").await;
    assert_eq!(newest(&case, &chat, 0).await, Some(-1), "still working");
    // An earlier finished answer is announced although a newer one is open.
    accept(&case, &chat, (3, "deep", "Another answer"), "input-0").await;
    accept(&case, &chat, (4, "fast", "On it"), "input-2").await;
    assert_eq!(newest(&case, &chat, 0).await, Some(3));
    sqlx::query("UPDATE production_runs SET state='succeeded' WHERE id=?")
        .bind(&deep)
        .execute(&case.store.pool)
        .await
        .unwrap();
    // The Deep turn ended silently: the Fast reply was the answer.
    accept(&case, &chat, (5, "deep", "NO_REPLY"), "input-2").await;
    assert_eq!(newest(&case, &chat, 3).await, Some(4));
    case.finish().await;
}

#[tokio::test]
async fn a_read_or_hidden_chat_is_not_unread() {
    let case = Case::new().await;
    let chat = case.conversation("synthetic-unread").await;
    accept(&case, &chat, (2, "deep", "The answer"), "input-1").await;
    let name = async |sequence| {
        case.store
            .push_unread_name(&case.owner, &chat, sequence)
            .await
            .unwrap()
    };
    assert_eq!(name(2).await.as_deref(), Some("synthetic-unread"));
    let key = SidebarKey::V2(chat.clone());
    case.store
        .mark_sidebar_read(&case.token, &case.owner, &key, 2)
        .await
        .unwrap();
    assert_eq!(name(2).await, None, "read");
    assert!(name(3).await.is_some(), "a later answer is unread");
    case.store
        .set_sidebar_hidden(&case.token, &case.owner, &key, true, None)
        .await
        .unwrap();
    assert_eq!(name(3).await, None, "hidden");
    assert!(case
        .store
        .push_conversation_name(&case.owner, &chat)
        .await
        .unwrap()
        .is_some());
    case.finish().await;
}

#[tokio::test]
async fn alerts_that_need_no_attention_are_left_out() {
    let case = Case::new().await;
    for (name, severity, state, action) in [
        ("critical", "crit", "firing", 0),
        ("action", "warn", "firing", 1),
        ("warning", "warn", "firing", 0),
        ("info", "info", "firing", 1),
        ("over", "ok", "resolved", 0),
    ] {
        sqlx::query(
            "INSERT INTO operator_alerts(id,owner_id,source,name,severity,state,action_item,title,first_seen,last_seen,count,resolved_at,updated_ms)
             VALUES(?1,?2,'synthetic',?1,?3,?4,?5,'Title '||?1,1,1,1,CASE WHEN ?4='resolved' THEN 1 END,1)",
        )
        .bind(name)
        .bind(case.owner.to_string())
        .bind(severity)
        .bind(state)
        .bind(action)
        .execute(&case.store.pool)
        .await
        .unwrap();
    }
    let mut alerts = case.store.push_alerts(&case.owner).await.unwrap();
    alerts.sort_by(|a, b| a.id.cmp(&b.id));
    let alert = |id: &str, critical| AlertAttention {
        id: id.into(),
        title: format!("Title {id}"),
        critical,
    };
    assert_eq!(alerts, [alert("action", false), alert("critical", true)]);
    assert!(
        case.store.push_owners().await.unwrap().is_empty(),
        "no device"
    );
    case.finish().await;
}
