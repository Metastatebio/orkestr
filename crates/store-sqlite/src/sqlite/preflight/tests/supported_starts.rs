use super::*;

/// Oldest published schema of each public release line: version 84 is the
/// `v2.0.0-beta.4` to `v2.0.0-beta.6` images, version 135 the first public
/// source of this repository. An older database cannot exist outside a test.
const SUPPORTED_STARTS: [i64; 2] = [84, 135];

async fn populated_payload_prefix(dir: &Directory) -> SqliteConnection {
    let mut conn = populated_dispatch_prefix(dir).await;
    for migration in sqlx::migrate!("./migrations").iter().skip(4).take(10) {
        conn.apply(migration).await.unwrap();
    }
    sqlx::raw_sql("INSERT INTO projects(id,owner_id,request_key,payload_digest,name) VALUES('production-project','owner','project-key','digest','Synthetic');
    INSERT INTO conversations(id,owner_id,project_id,sequence) VALUES('production-conversation','owner','production-project',3);
    INSERT INTO messages VALUES('production-message','owner','production-conversation','production-input','digest','synthetic','owner',1);
    INSERT INTO events(id,owner_id,conversation_id,message_id,sequence) VALUES('production-input-event','owner','production-conversation','production-message',1);
    INSERT INTO session_bindings(id,owner_id,conversation_id,role,provider_kind,provider_namespace,native_session_id,state) VALUES('production-session','owner','production-conversation','deep','codex','synthetic','production-native','busy');
    INSERT INTO production_supervisors VALUES('production-context','owner','codex','synthetic','key','production-incarnation',1,9999999999999);
    INSERT INTO production_readiness VALUES('production-session','production-context','production-incarnation','synthetic-v1','ready','digest');
    INSERT INTO production_runs VALUES('production-run','production-context','production-incarnation','owner','production-conversation','production-session','production-native','codex',1,'production-message','production-input-event',1,1,'production-key','digest',1,1,9999999999999,1,'awaiting_acceptance','delivery_unknown',NULL,NULL,NULL);
    INSERT INTO production_run_leases VALUES('production-run',1,9999999999999,1,'execution');
    INSERT INTO reasoning_inbox(conversation_id,sequence,message_id,event_id,state,claimant_session_id,claim_generation,claim_deadline_ms,admitted_run_id) VALUES('production-conversation',1,'production-message','production-input-event','consumed','production-session',1,9999999999999,'production-run');
    INSERT INTO events(id,owner_id,conversation_id,sequence,kind,schema_version) VALUES('progress','owner','production-conversation',2,'provider_observed',8),('completion','owner','production-conversation',3,'provider_observed',5);
    INSERT INTO outbox(event_id) VALUES('production-input-event'),('progress'),('completion');
    INSERT INTO production_observations VALUES('progress','production-run',1,'progress-digest','progress',1,1,'running'),('completion','production-run',2,'completion-digest','completed_proposal',1,1,'awaiting_acceptance');
    INSERT INTO production_payloads VALUES('payload','progress','owner','production-conversation','production-run','synthetic progress');").execute(&mut conn).await.unwrap();
    conn
}

async fn capture(conn: &mut SqliteConnection) -> BTreeMap<String, (Vec<String>, Vec<String>)> {
    let tables: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .fetch_all(&mut *conn).await.unwrap();
    let mut result = BTreeMap::new();
    for table in tables {
        let columns: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT name FROM pragma_table_info('{table}') ORDER BY cid"
        ))
        .fetch_all(&mut *conn)
        .await
        .unwrap();
        let rows = selected(conn, &table, &columns, None).await;
        result.insert(table, (columns, rows));
    }
    result
}
async fn selected(
    conn: &mut SqliteConnection,
    table: &str,
    columns: &[String],
    prefix: Option<i64>,
) -> Vec<String> {
    let expression = columns
        .iter()
        .map(|c| format!("quote(\"{c}\")"))
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    let filter = if table == "_sqlx_migrations" {
        format!(" WHERE version<={}", prefix.unwrap_or(i64::MAX))
    } else {
        String::new()
    };
    sqlx::query_scalar(&format!(
        "SELECT {expression} AS row FROM \"{table}\"{filter} ORDER BY row"
    ))
    .fetch_all(conn)
    .await
    .unwrap()
}

#[tokio::test]
async fn supported_starts_upgrade_a_copy_and_keep_every_row_and_the_source() {
    for prefix in SUPPORTED_STARTS {
        let dir = Directory::new();
        let mut conn = populated_payload_prefix(&dir).await;
        for migration in sqlx::migrate!("./migrations")
            .iter()
            .filter(|m| m.version > 14 && m.version <= prefix)
        {
            conn.apply(migration).await.unwrap();
        }
        let before = capture(&mut conn).await;
        conn.close().await.unwrap();
        let original = fs::read(dir.db()).unwrap();
        let rollback = dir.0.join("untouched-backup.sqlite3");
        fs::copy(dir.db(), &rollback).unwrap();
        let candidate = dir.0.join("candidate.sqlite3");
        fs::copy(dir.db(), &candidate).unwrap();
        let store = Store::open(&candidate).await.unwrap();
        let mut upgraded = raw(&candidate).await;
        for (table, (columns, rows)) in &before {
            assert_eq!(
                selected(&mut upgraded, table, columns, Some(prefix)).await,
                *rows,
                "prefix {prefix}, table {table}"
            );
        }
        let directory: Vec<String> = sqlx::query_scalar("SELECT quote(d.row_sequence)||'|'||quote(d.conversation_id)||'|'||quote(d.owner_id)||'|'||quote(d.name)||'|'||quote(d.request_key)||'|'||quote(d.payload_digest)||'|'||quote(c.standalone) FROM conversation_directory d JOIN conversations c ON c.id=d.conversation_id AND c.owner_id=d.owner_id ORDER BY d.row_sequence")
            .fetch_all(&mut upgraded).await.unwrap();
        assert_eq!(
            directory,
            vec![
                "1|'conversation'|'owner'|'Assistant'|NULL|NULL|0",
                "2|'production-conversation'|'owner'|'Synthetic'|NULL|NULL|0",
            ],
            "derived directory and legacy scope: {prefix}"
        );
        for table in [
            "execution_window_open_failures",
            "execution_window_open_failure_inputs",
            "execution_window_failed_resume_metadata",
            "production_run_failures",
            "production_run_lapses",
            "production_lapsed_retirements",
            "worker_task_failures",
            "production_abandonment_causes",
            "production_run_lost_failures",
            "dormant_timer_targets",
            "execution_window_queue",
            "production_failure_classes",
            "workspace_exec_profiles",
            "workspace_exec_delegations",
            "workspace_exec_results",
            "production_stopped_retirements",
            "attachment_manifests",
            "attachment_objects",
            "attachment_imports",
            "attachment_removals",
            "workspace_projects",
            "workspace_session_projects",
            "workspace_launches",
            "execution_windows",
            "execution_window_inputs",
            "memory_settings",
            "memory_records",
            "memory_decisions",
            "automatic_reply_routes",
            "automatic_reply_permissions",
            "automatic_reply_inputs",
            "automatic_reply_sends",
            "worker_tool_results",
            "durable_timer_authorities",
            "production_steering",
            "production_steering_turns",
            "worker_running_budgets",
            "archived_history_sources",
            "archived_history_messages",
            "archived_history_quarantine",
            "execution_window_reconciliations",
            "production_run_abandonments",
            "execution_window_released_inputs",
            "production_abandoned_retirements",
            "conversation_fast_settings",
            "conversation_settings",
            "desktop_bindings",
            "desktop_leases",
            "legacy_worker_links",
            "legacy_worker_transitions",
            "tracker_source_selections",
            "tracker_scan_authorities",
            "tracker_scan_attempts",
            "tracker_scan_receipts",
            "tracker_automation_decisions",
            "tracker_automation_settings",
            "tracker_local_sources",
            "tracker_check_cancellations",
            "tracker_manual_checks",
            "tracker_action_digests",
            "encrypted_uploads",
            "encrypted_upload_chunks",
            "local_file_grants",
            "local_file_requests",
        ] {
            let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(&mut upgraded)
                .await
                .unwrap();
            assert_eq!(count, 0, "no retroactive authority: {prefix}/{table}");
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT max(version) FROM _sqlx_migrations")
                .fetch_one(&mut upgraded)
                .await
                .unwrap(),
            sqlx::migrate!("./migrations")
                .iter()
                .last()
                .unwrap()
                .version
        );
        assert!(sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&mut upgraded)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
                .fetch_one(&mut upgraded)
                .await
                .unwrap(),
            "ok"
        );
        upgraded.close().await.unwrap();
        store.close().await;
        Store::open(&candidate).await.unwrap().close().await;
        assert_eq!(fs::read(dir.db()).unwrap(), original);
        assert_eq!(fs::read(rollback).unwrap(), original);
    }
}
