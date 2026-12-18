use super::*;
use serde_json::json;
use sqlx::Connection;

const NOW: i64 = 1_797_552_000_000; // 2026-12-18 UTC
const CHAT: &str = "ddf714da-8261-44ba-9d6f-6ba55b17728a";
const PAYLOAD: &str = "fc3d1249-2964-4aeb-8903-f2b5cb9a6f36";

async fn fixture() -> (SqliteConnection, Scope) {
    let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("./migrations").run(&mut db).await.unwrap();
    // Inert fixture rows only. Unused admission references are synthetic.
    sqlx::raw_sql(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO owners(id,username,password_hash) VALUES ('owner','fixture','fixture-placeholder');",
    )
    .execute(&mut db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO conversations(id,owner_id,sequence,standalone) VALUES (?,'owner',0,1)",
    )
    .bind(CHAT)
    .execute(&mut db)
    .await
    .unwrap();
    let scope = Scope {
        owner_id: "owner".into(),
        conversation_id: CHAT.into(),
        domains: json!([RESULTS, RESULT_TEXT, EXECUTION, HELD_INPUTS]).to_string(),
        eligible: true,
        deadline_watcher_seq: None,
    };
    (db, scope)
}

async fn seed_run(db: &mut SqliteConnection, run: &str, scope_sequence: i64) {
    sqlx::query(
        "INSERT INTO production_runs(
            id,context_id,incarnation_id,owner_id,conversation_id,session_id,native_session_id,
            provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,
            request_key,input_digest,lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state
         ) VALUES(?1,'context','incarnation','owner',?2,'binding','native','codex',1,'message','opening',
            ?3,1,?1,'digest',2,2,100,1,'succeeded','delivery_unknown')",
    )
    .bind(run)
    .bind(CHAT)
    .bind(scope_sequence)
    .execute(db)
    .await
    .unwrap();
}

fn request(route: Route) -> ReadRequest {
    ReadRequest {
        route,
        chat: Some(ConversationId(CHAT.parse().unwrap())),
        selector: None,
        query: Query::default(),
        grant: None,
    }
}

async fn measured(
    db: &mut SqliteConnection,
    scope: &Scope,
    request: &ReadRequest,
    label: &str,
) -> Result<Value> {
    let (result, steps) = counted_read(db, scope, request, 100).await;
    println!("{label}: {steps} VM steps (100-step sampling)");
    assert!(steps + 100 < 3_000_000);
    result
}

async fn counted_read(
    db: &mut SqliteConnection,
    scope: &Scope,
    request: &ReadRequest,
    interval: i32,
) -> (Result<Value>, u64) {
    let steps = Arc::new(AtomicU64::new(0));
    let count = steps.clone();
    db.lock_handle()
        .await
        .unwrap()
        .set_progress_handler(interval, move || {
            let interval = interval as u64;
            count.fetch_add(interval, Ordering::Relaxed) + interval < 3_000_000
        });
    let result = read(db, scope, request, NOW).await;
    db.lock_handle().await.unwrap().remove_progress_handler();
    (result, steps.load(Ordering::Relaxed))
}

#[tokio::test]
async fn capability_read_observation_budget_is_shared_by_the_page_and_caps_exact_reads() {
    const OLDER_PAYLOAD: &str = "c45172f7-14b6-44bd-b333-805c10011ad6";
    const MISSING_PAYLOAD: &str = "25cbf6d2-8e54-4d61-9a4f-2eda00051e85";
    const OTHER_CHAT: &str = "61e5e3a9-a0db-4807-96f5-8bedae96b55f";
    let (mut db, scope) = fixture().await;
    seed_run(&mut db, "source", 1).await;
    // This second run proves that exhaustion applies to the whole page.
    seed_run(&mut db, "second", 2).await;
    sqlx::query(
        "INSERT INTO events(id,owner_id,conversation_id,sequence,kind,schema_version,occurred_at) VALUES
         ('older-progress','owner',?1,1000000,'provider_observed',8,'2026-12-17T00:00:00.000Z'),
         ('canonical-progress','owner',?1,1000001,'provider_observed',8,'2026-12-17T00:00:00.000Z'),
         ('canonical-completion','owner',?1,1600003,'provider_observed',5,'2026-12-17T00:00:00.000Z'),
         ('canonical-acceptance','owner',?1,1600004,'execution_accepted',9,'2026-12-17T00:00:00.000Z'),
         ('second-completion','owner',?1,1600005,'provider_observed',5,'2026-12-17T00:00:00.000Z'),
         ('second-acceptance','owner',?1,1600006,'execution_accepted',9,'2026-12-17T00:00:00.000Z')",
    )
    .bind(CHAT)
    .execute(&mut db)
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO production_observations VALUES
         ('older-progress','source',50001,'digest','progress',2,2,'running'),
         ('canonical-progress','source',50002,'digest','progress',2,2,'running'),
         ('canonical-completion','source',650003,'digest','completed_proposal',2,2,'awaiting_acceptance'),
         ('second-completion','second',1,'digest','completed_proposal',2,2,'awaiting_acceptance');",
    )
    .execute(&mut db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO production_acceptances VALUES
         ('source','owner',?,'canonical-completion','canonical-acceptance','accepted',1,2),
         ('second','owner',?,'second-completion','second-acceptance','second-accepted',1,2)",
    )
    .bind(CHAT)
    .bind(CHAT)
    .execute(&mut db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO production_payloads(id,event_id,owner_id,conversation_id,run_id,text)
         VALUES (?1,'canonical-progress','owner',?2,'source','fixture'),
                (?3,'older-progress','owner',?2,'source','older fixture')",
    )
    .bind(PAYLOAD)
    .bind(CHAT)
    .bind(OLDER_PAYLOAD)
    .execute(&mut db)
    .await
    .unwrap();

    let mut page = request(Route::AcceptedResults);
    page.query.after = Some(1_600_003);
    let mut exact = request(Route::ResultPayload);
    exact.selector = Some(PAYLOAD.into());
    let found = measured(&mut db, &scope, &page, "accepted page before backlog")
        .await
        .unwrap();
    assert_eq!(found["items"][0]["payload_id"], PAYLOAD);
    assert_eq!(found["items"][1]["payload_incomplete"], false);
    assert_eq!(found["incomplete"], false);
    let body = measured(&mut db, &scope, &exact, "exact payload before backlog")
        .await
        .unwrap();
    assert_eq!(body["text"], "fixture");

    sqlx::query(
        "WITH RECURSIVE n(i) AS (VALUES(50003) UNION ALL SELECT i+1 FROM n WHERE i<650002)
         INSERT INTO events(id,owner_id,conversation_id,sequence,kind,schema_version,occurred_at)
         SELECT 'approval-'||i,'owner',?1,950000+i,'provider_observed',5,'2026-12-17T00:00:00.000Z' FROM n",
    )
    .bind(CHAT)
    .execute(&mut db)
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO production_observations
         SELECT id,'source',sequence-950000,'digest','approval_requested',2,2,'running'
         FROM events WHERE sequence BETWEEN 1000003 AND 1600002;
         ANALYZE;",
    )
    .execute(&mut db)
    .await
    .unwrap();

    let found = measured(
        &mut db,
        &scope,
        &page,
        "accepted page with 600,000 non-progress observations",
    )
    .await
    .unwrap();
    assert_eq!(found["items"].as_array().unwrap().len(), 2);
    assert_eq!(found["items"][0]["payload_incomplete"], true);
    assert!(found["items"][0]["payload_id"].is_null());
    assert_eq!(found["items"][1]["payload_incomplete"], true);
    assert_eq!(found["incomplete"], true);
    for (id, label) in [
        (
            PAYLOAD,
            "unproven exact payload with 600,000 non-progress observations",
        ),
        (
            OLDER_PAYLOAD,
            "noncanonical exact payload with 600,000 non-progress observations",
        ),
        (MISSING_PAYLOAD, "missing exact payload"),
    ] {
        exact.selector = Some(id.into());
        assert!(matches!(
            measured(&mut db, &scope, &exact, label).await,
            Err(ResourceError::NotFound)
        ));
    }

    // Both requests target the caller's chat. Only the selector differs.
    sqlx::query(
        "INSERT INTO conversations(id,owner_id,sequence,standalone) VALUES (?,'owner',0,1)",
    )
    .bind(OTHER_CHAT)
    .execute(&mut db)
    .await
    .unwrap();
    let other_scope = Scope {
        owner_id: scope.owner_id.clone(),
        conversation_id: OTHER_CHAT.into(),
        domains: scope.domains.clone(),
        eligible: true,
        deadline_watcher_seq: None,
    };
    exact.chat = Some(ConversationId(OTHER_CHAT.parse().unwrap()));
    exact.selector = Some(MISSING_PAYLOAD.into());
    let (missing, missing_steps) = counted_read(&mut db, &other_scope, &exact, 1).await;
    exact.selector = Some(PAYLOAD.into());
    let (out_of_chat, out_of_chat_steps) = counted_read(&mut db, &other_scope, &exact, 1).await;
    assert!(matches!(missing, Err(ResourceError::NotFound)));
    assert!(matches!(out_of_chat, Err(ResourceError::NotFound)));
    println!(
        "Exact payload refusal VM steps: missing {missing_steps}, out of chat {out_of_chat_steps}"
    );
    assert!(
        missing_steps.abs_diff(out_of_chat_steps) <= 2,
        "missing payload used {missing_steps} VM steps, out-of-chat payload used {out_of_chat_steps}"
    );

    page.query.after = Some(1_600_004);
    let next = read(&mut db, &scope, &page, NOW).await.unwrap();
    assert_eq!(next["items"][0]["run_id"], "second");
    assert_eq!(next["items"][0]["payload_incomplete"], false);
}

#[tokio::test]
async fn capability_read_execution_seeks_deep_runs_and_reports_capped_evidence() {
    const CANONICAL_RUN: &str = "78f57dd0-966d-48e9-bbc2-60fd61d86adb";
    let (mut db, scope) = fixture().await;
    seed_run(&mut db, CANONICAL_RUN, 1).await;
    sqlx::query("UPDATE production_runs SET state='running' WHERE id=?")
        .bind(CANONICAL_RUN)
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<600000)
         INSERT INTO production_runs(
            id,context_id,incarnation_id,owner_id,conversation_id,session_id,native_session_id,
            provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,
            request_key,input_digest,lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state,role
         )
         SELECT 'fast-'||i,'context','incarnation','owner',?1,'fast-binding','native','codex',1,
            'message-'||i,'fast-event-'||i,i+1,0,'fast-request-'||i,'digest',2,2,100,1,
            'succeeded','delivery_unknown','fast' FROM n",
    )
    .bind(CHAT)
    .execute(&mut db)
    .await
    .unwrap();
    for sql in [
        "INSERT INTO messages(id,owner_id,conversation_id,request_key,payload_digest,text,actor_kind,sequence)
         VALUES ('input','owner',?1,'input-request','digest','fixture','owner',600002)",
        "INSERT INTO events(id,owner_id,conversation_id,message_id,sequence)
         VALUES ('input-event','owner',?1,'input',600002)",
        "INSERT INTO reasoning_inbox(conversation_id,sequence,message_id,event_id)
         VALUES (?1,600002,'input','input-event')",
        "INSERT INTO session_bindings(id,owner_id,conversation_id,role,deep_slot)
         VALUES ('parallel-binding','owner',?1,'deep',1)",
    ] {
        sqlx::query(sql).bind(CHAT).execute(&mut db).await.unwrap();
    }
    sqlx::raw_sql("ANALYZE;").execute(&mut db).await.unwrap();

    let mut execution = request(Route::Execution);
    let found = measured(
        &mut db,
        &scope,
        &execution,
        "execution status with 600,000 newer Fast runs",
    )
    .await
    .unwrap();
    assert_eq!(found["run_id"], CANONICAL_RUN);
    assert_eq!(found["phase"], "running");
    assert_eq!(found["control_revision"], 2);
    assert_eq!(found["eligible_input_available"], true);
    assert_eq!(found["incomplete"], false);

    sqlx::query(
        "INSERT INTO production_runs(
            id,context_id,incarnation_id,owner_id,conversation_id,session_id,native_session_id,
            provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,
            request_key,input_digest,lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state,role,deep_slot
         )
         SELECT 'parallel-'||scope_sequence,context_id,incarnation_id,owner_id,conversation_id,
            'parallel-binding',native_session_id,provider_kind,binding_generation,message_id,event_id,
            scope_sequence,1,'parallel-request-'||scope_sequence,input_digest,lease_generation,
            dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state,'deep',1
         FROM production_runs WHERE owner_id='owner' AND conversation_id=?1
           AND role='fast' AND scope_sequence BETWEEN 2 AND 2002",
    )
    .bind(CHAT)
    .execute(&mut db)
    .await
    .unwrap();
    let capped = measured(
        &mut db,
        &scope,
        &execution,
        "execution status with 2,001 newer parallel Deep runs",
    )
    .await
    .unwrap();
    for field in [
        "run_id",
        "phase",
        "control_revision",
        "eligible_input_available",
    ] {
        assert!(capped[field].is_null(), "{field}");
    }
    assert_eq!(capped["incomplete"], true);

    execution.query.run_id = Some(CANONICAL_RUN.parse().unwrap());
    let exact = measured(
        &mut db,
        &scope,
        &execution,
        "exact Deep run with capped history",
    )
    .await
    .unwrap();
    assert_eq!(exact["run_id"], CANONICAL_RUN);
    assert_eq!(exact["eligible_input_available"], false);
    assert_eq!(exact["incomplete"], false);

    execution.query.run_id = None;
    sqlx::raw_sql("DELETE FROM production_runs WHERE id='parallel-2002';")
        .execute(&mut db)
        .await
        .unwrap();
    let found = read(&mut db, &scope, &execution, NOW).await.unwrap();
    assert_eq!(found["run_id"], CANONICAL_RUN);
    assert_eq!(found["incomplete"], false);
}

#[tokio::test]
async fn capability_read_inbox_budget_separates_empty_incomplete_and_available() {
    let (mut db, scope) = fixture().await;
    seed_run(&mut db, "source", 1).await;
    sqlx::raw_sql(
        "CREATE TEMP TABLE fixture_sequence(i INTEGER PRIMARY KEY);
         WITH RECURSIVE n(i) AS (VALUES(70000) UNION ALL SELECT i+1 FROM n WHERE i<369999)
         INSERT INTO fixture_sequence SELECT i FROM n;",
    )
    .execute(&mut db)
    .await
    .unwrap();
    for sql in [
        "INSERT INTO messages(id,owner_id,conversation_id,request_key,payload_digest,text,actor_kind,sequence)
         SELECT 'held-message-'||i,'owner',?1,'held-request-'||i,'fixture','fixture','owner',i FROM fixture_sequence",
        "INSERT INTO events(id,owner_id,conversation_id,message_id,sequence)
         SELECT 'held-event-'||sequence,owner_id,conversation_id,id,sequence FROM messages WHERE conversation_id=?1",
        "INSERT INTO reasoning_inbox(conversation_id,sequence,message_id,event_id)
         SELECT conversation_id,sequence,message_id,id FROM events WHERE conversation_id=?1",
        "INSERT INTO events(id,owner_id,conversation_id,sequence,kind,schema_version)
         VALUES ('cancel-event','owner',?1,370000,'cancellation_requested',6)",
        "INSERT INTO production_stop_boundaries VALUES ('cancel-event','owner',?1,'source',369999)",
        "INSERT INTO production_held_inputs
         SELECT event_id,conversation_id,sequence,message_id,'cancel-event','stop_boundary'
         FROM reasoning_inbox WHERE conversation_id=?1",
    ] {
        sqlx::query(sql).bind(CHAT).execute(&mut db).await.unwrap();
    }
    sqlx::query("ANALYZE").execute(&mut db).await.unwrap();

    let requests = [
        (
            request(Route::HeldInputs),
            "held-input page with 300,000 Stop-held rows",
        ),
        (
            request(Route::Execution),
            "execution status with 300,000 Stop-held rows",
        ),
    ];
    for (request, label) in &requests {
        let value = measured(&mut db, &scope, request, label).await.unwrap();
        assert_eq!(value["incomplete"], true);
        assert!(value["eligible_input_available"].is_null());
    }
    sqlx::query("UPDATE production_runs SET state='running' WHERE id='source'")
        .execute(&mut db)
        .await
        .unwrap();
    let execution = &requests[1].0;
    let steering = measured(
        &mut db,
        &scope,
        execution,
        "running execution with 300,000 Stop-held rows",
    )
    .await
    .unwrap();
    assert_eq!(steering["phase"], "running");
    assert_eq!(steering["incomplete"], true);
    assert!(steering["eligible_input_available"].is_null());
    sqlx::query("DELETE FROM production_held_inputs WHERE event_id='held-event-369999'")
        .execute(&mut db)
        .await
        .unwrap();
    for (request, _) in &requests {
        let value = read(&mut db, &scope, request, NOW).await.unwrap();
        assert_eq!(value["incomplete"], false);
        assert_eq!(value["eligible_input_available"], true);
    }
    sqlx::query("DELETE FROM reasoning_inbox WHERE sequence>=70003")
        .execute(&mut db)
        .await
        .unwrap();
    for (request, _) in &requests {
        let value = read(&mut db, &scope, request, NOW).await.unwrap();
        assert_eq!(value["incomplete"], false);
        assert_eq!(value["eligible_input_available"], false);
    }
}
