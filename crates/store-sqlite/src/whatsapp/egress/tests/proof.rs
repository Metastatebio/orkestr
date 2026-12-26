use super::*;
use serde_json::json;
use sqlx::Connection;

const MANIFEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const DOWN: &str =
    include_str!("../../../../migrations-down/0145_whatsapp_delivery_proof.down.sql");
const GUARDS: &str =
    include_str!("../../../../migrations-down/0145_whatsapp_delivery_proof.guards.json");

pub(crate) async fn downgrade_empty_delivery_proof(tx: &mut SqliteConnection) -> Result<()> {
    for name in serde_json::from_str::<serde_json::Value>(GUARDS).unwrap()["must_be_empty"]
        .as_array()
        .unwrap()
    {
        let used: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM {})",
            name.as_str().unwrap()
        ))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if used {
            return Err(RuntimeStoreError::Conflict);
        }
    }
    sqlx::raw_sql(DOWN).execute(&mut *tx).await.map_err(db)?;
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=145")
        .execute(tx)
        .await
        .map_err(db)?;
    Ok(())
}

#[tokio::test]
async fn migration_after_0143_preserves_schema_and_refuses_used_state() {
    verify_upgrade_and_downgrade(false).await;
}

#[tokio::test]
async fn migration_after_real_0144_preserves_mcp_rows_and_refuses_used_state() {
    verify_upgrade_and_downgrade(true).await;
}

async fn verify_upgrade_and_downgrade(with_0144: bool) {
    use sqlx::migrate::Migrate;
    let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
    conn.ensure_migrations_table().await.unwrap();
    let migrations = sqlx::migrate!("./migrations");
    for migration in migrations.iter().filter(|row| row.version < 144) {
        conn.apply(migration).await.unwrap();
    }
    if with_0144 {
        conn.apply(&crate::preflight::mcp_oauth_checkpoint())
            .await
            .unwrap();
        sqlx::query("INSERT INTO mcp_oauth_clients VALUES('fixture-client','fixture','[\"https://example.test/\"]','none',NULL,'registered',0)")
            .execute(&mut conn).await.unwrap();
    }
    let schema = |sql: &'static str| sqlx::query_as::<_, (String, String, String)>(sql);
    const SCHEMA: &str =
        "SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name";
    let before = schema(SCHEMA).fetch_all(&mut conn).await.unwrap();
    let migration = migrations.iter().find(|row| row.version == 145).unwrap();
    let checksum: String = migration
        .checksum
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(
        checksum,
        include_str!("../../../../migrations-down/0145_whatsapp_delivery_proof.sha384").trim()
    );
    conn.apply(migration).await.unwrap();
    let guarded: serde_json::Value = serde_json::from_str(GUARDS).unwrap();
    let added: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
            .fetch_all(&mut conn)
            .await
            .unwrap()
            .into_iter()
            .filter(|table| {
                !before
                    .iter()
                    .any(|(kind, name, _)| kind == "table" && name == table)
            })
            .collect();
    let mut expected: Vec<_> = guarded["must_be_empty"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    expected.sort_unstable();
    assert_eq!(added, expected);
    for table in added {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(&mut conn)
                .await
                .unwrap(),
            0
        );
    }
    assert!(sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&mut conn)
        .await
        .unwrap()
        .is_empty());
    sqlx::raw_sql(
        "INSERT INTO whatsapp_transport_accounts(account_id,peer_id) VALUES('fixture-account','fixture-peer');
         INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state)
             VALUES('fixture-account',0,'legacy','inactive');",
    ).execute(&mut conn).await.unwrap();
    sqlx::query("INSERT INTO whatsapp_export_cuts VALUES('fixture-account',1,?,'[]')")
        .bind(MANIFEST)
        .execute(&mut conn)
        .await
        .unwrap();
    let mut tx = conn.begin().await.unwrap();
    assert!(matches!(
        downgrade_empty_delivery_proof(&mut tx).await,
        Err(RuntimeStoreError::Conflict)
    ));
    tx.rollback().await.unwrap();
    assert_eq!(
        conn.list_applied_migrations()
            .await
            .unwrap()
            .last()
            .unwrap()
            .version,
        145
    );
    sqlx::query("DELETE FROM whatsapp_export_cuts")
        .execute(&mut conn)
        .await
        .unwrap();
    let mut tx = conn.begin().await.unwrap();
    downgrade_empty_delivery_proof(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        conn.list_applied_migrations()
            .await
            .unwrap()
            .last()
            .unwrap()
            .version,
        if with_0144 { 144 } else { 143 }
    );
    assert_eq!(before, schema(SCHEMA).fetch_all(&mut conn).await.unwrap());
    if with_0144 {
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT client_id FROM mcp_oauth_clients")
                .fetch_one(&mut conn)
                .await
                .unwrap(),
            "fixture-client"
        );
    }
}

async fn enroll(case: &Case) {
    let settings = EgressSettings::from_reviewed_adapter(
        &json!({"owner_only_verified":true,"participants":[],"progress_updates":true}),
        true,
    )
    .unwrap();
    let mut tx = case.store.begin_writer().await.unwrap();
    assert_eq!(
        enroll_whatsapp_egress_policy_in(&mut tx, &case.route, 1, &settings, MANIFEST)
            .await
            .unwrap(),
        1
    );
    tx.commit().await.unwrap();
}

async fn open_cut(case: &Case) {
    let mut tx = case.store.begin_writer().await.unwrap();
    open_whatsapp_export_cut_in(
        &mut tx,
        &case.route.account_id,
        7,
        MANIFEST,
        &[ExportCohort {
            route: case.route.clone(),
            legacy_thread: "v1-thread".into(),
            producer_starts: [
                ("legacy_outbox".into(), 1),
                ("legacy_rediscovery".into(), 1),
                ("reply".into(), 0),
            ]
            .into(),
        }],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

fn source(case: &Case) -> ExportSource {
    ExportSource {
        key: ExportKey {
            binding_id: case.route.binding_id.clone(),
            producer: "reply".into(),
            export_id: "export-1".into(),
        },
        cut_generation: 7,
        parent_public_message_id: "v1-parent".into(),
        source_id: "core-reply".into(),
        source_revision: 3,
        source_cursor: 1,
        adoption_ref: Some("durable-original".into()),
    }
}

fn group(input: Uuid, export: &str, text: &str) -> ExportGroup {
    ExportGroup {
        input,
        effect_id: export.to_owned(),
        parts: vec![ReplyPart {
            action_json: json!({"type":"message","text":text}).to_string(),
            file: None,
        }],
    }
}

fn coverage(case: &Case) -> Vec<ProducerCoverage> {
    [
        ("reply", ["export-1".to_owned()].into()),
        ("legacy_outbox", Default::default()),
        ("legacy_rediscovery", Default::default()),
    ]
    .into_iter()
    .map(|(producer, exports)| {
        let mut row = ProducerCoverage {
            binding_id: case.route.binding_id.clone(),
            producer: producer.to_owned(),
            through: 1,
            source_digest: String::new(),
            exports,
        };
        row.source_digest = row
            .export_digest(i64::from(row.producer != "reply"))
            .unwrap();
        row
    })
    .collect()
}

async fn finish_part(case: &Case, send: &str, provider: &str) {
    let pending = case.begin(send, None).await.unwrap();
    let mut frames = Vec::new();
    case.send(pending, &mut frames).await.unwrap();
    case.store
        .record_whatsapp_outcome(
            &case.peer,
            &case.route,
            send,
            &frames[0].attempt_id,
            10,
            &CorrelatedOutcome::Receipt {
                id: format!("receipt-{provider}"),
                state: DeliveryState::Accepted,
                provider_message_id: Some(provider.to_owned()),
            },
        )
        .await
        .unwrap();
}

async fn fence(case: &Case) -> sqlx::Transaction<'static, sqlx::Sqlite> {
    case.store.retire_whatsapp_sender(&case.peer).await.unwrap();
    let mut tx = case.store.begin_writer().await.unwrap();
    sqlx::raw_sql(
        "UPDATE whatsapp_sender_accounts SET owner_kind='legacy',state='inactive';
         UPDATE whatsapp_transport_accounts SET enabled=0,session_active=0,session_epoch='0000000000000000002';
         UPDATE whatsapp_sends SET state='refused',retry_at_ms=NULL WHERE state IN ('queued','retry_wait');",
    ).execute(&mut *tx).await.unwrap();
    tx
}

async fn seal(
    case: &Case,
    tx: &mut SqliteConnection,
    coverage: &[ProducerCoverage],
) -> Result<SealedReversal> {
    let fences = self::coverage(case)
        .into_iter()
        .map(|row| ProducerFence {
            binding_id: row.binding_id,
            producer: row.producer,
            through: row.through,
            source_digest: row.source_digest,
        })
        .collect::<Vec<_>>();
    seal_whatsapp_reversal_in(
        tx,
        &case.route.account_id,
        7,
        MANIFEST,
        2,
        &fences,
        coverage,
    )
    .await
}

#[tokio::test]
async fn reviewed_policy_requires_empty_full_list_and_revision_fences_a_prepared_write() {
    let case = Case::new().await;
    assert!(!case
        .store
        .whatsapp_egress_policy(&case.route)
        .await
        .unwrap()
        .settings
        .owner_only());
    for role in ["member", "none"] {
        let binding = json!({"owner_only_verified":true,"participants":[{"role":role}]});
        let settings = EgressSettings::from_reviewed_adapter(&binding, true).unwrap();
        assert!(!settings.owner_only());
    }
    assert!(
        EgressSettings::from_reviewed_adapter(&json!({"owner_only_verified":"true"}), false)
            .is_err()
    );
    enroll(&case).await;
    assert!(matches!(
        case.queue("unplanned", "text").await,
        Err(RuntimeStoreError::Fenced)
    ));
    open_cut(&case).await;
    let ids = case
        .handle
        .queue_whatsapp_export(
            &case.credential,
            &case.producer,
            &case.route,
            &source(&case),
            case.input,
            |settings| {
                assert!(settings.admits_work_notice());
                Ok(ExportBody::WorkNotice(vec![group(
                    case.input,
                    "export-1",
                    "owner rendering",
                )]))
            },
        )
        .await
        .unwrap();
    let pending = case.begin(&ids[0], None).await.unwrap();
    let reopened = Store::open(&case.db_path).await.unwrap();
    let loaded = reopened.whatsapp_egress_policy(&case.route).await.unwrap();
    assert!(loaded.settings.owner_only());
    let owner = reopened
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap()
        .0;
    let browser = "browser:policy-fixture";
    reopened.save_session(browser, &owner).await.unwrap();
    let mut updated = loaded.settings.clone();
    updated.owner_only_verified = false;
    assert_eq!(
        reopened
            .update_whatsapp_egress_policy(browser, &case.route, 1, &updated, None)
            .await
            .unwrap(),
        PolicyUpdate::Applied(2)
    );
    let mut frames = Vec::new();
    assert!(matches!(
        case.send(pending, &mut frames).await,
        Err(RuntimeStoreError::Fenced)
    ));
    assert!(frames.is_empty());
    assert!(matches!(
        reopened
            .update_whatsapp_egress_policy(browser, &case.route, 2, &loaded.settings, None)
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    for members in [vec![], vec!["different-member".to_owned()]] {
        assert_eq!(
            reopened
                .update_whatsapp_egress_policy(
                    browser,
                    &case.route,
                    2,
                    &loaded.settings,
                    Some(LeafMembership {
                        peer: &case.peer,
                        chat_id: &case.route.chat_id,
                        members: &members,
                        owner_accounts: &["owner-device".into()],
                    }),
                )
                .await
                .unwrap(),
            PolicyUpdate::MembershipDiscrepancy
        );
    }
    assert_eq!(
        reopened
            .whatsapp_egress_policy(&case.route)
            .await
            .unwrap()
            .revision,
        2
    );
    assert_eq!(
        reopened
            .update_whatsapp_egress_policy(
                browser,
                &case.route,
                2,
                &loaded.settings,
                Some(LeafMembership {
                    peer: &case.peer,
                    chat_id: &case.route.chat_id,
                    members: &["owner-device".into()],
                    owner_accounts: &["owner-device".into()],
                }),
            )
            .await
            .unwrap(),
        PolicyUpdate::Applied(3)
    );
}

#[tokio::test]
async fn whole_export_records_all_group_ids_and_requires_exact_frozen_coverage() {
    let case = Case::new().await;
    open_cut(&case).await;
    let second = case
        .handle
        .register_automatic_reply_input(
            &case.credential,
            &case.producer,
            Uuid::new_v4(),
            "synthetic-second",
        )
        .await
        .unwrap()
        .input_id;
    let plan = source(&case);
    let queue = |last| {
        case.handle.queue_whatsapp_export(
            &case.credential,
            &case.producer,
            &case.route,
            &plan,
            case.input,
            move |_| {
                Ok(ExportBody::Output(vec![
                    group(case.input, "export-1", "first"),
                    group(last, "export-1#1", "second"),
                ]))
            },
        )
    };
    assert!(queue(Uuid::new_v4()).await.is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM whatsapp_sends")
        .fetch_one(&case.store.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let ids = queue(second).await.unwrap();
    assert_eq!(queue(second).await.unwrap(), ids);
    finish_part(&case, &ids[0], "provider-first").await;
    finish_part(&case, &ids[1], "provider-second").await;
    let mut tx = fence(&case).await;
    let all = coverage(&case);
    assert!(seal(&case, &mut tx, &all[..1]).await.is_err());
    let mut stale = all.clone();
    stale[0].through = 0;
    assert!(seal(&case, &mut tx, &stale).await.is_err());
    let mut extra = all.clone();
    extra[0].exports.insert("legacy-on-restart".into());
    assert!(seal(&case, &mut tx, &extra).await.is_err());
    sqlx::query("DELETE FROM whatsapp_export_parts WHERE ordinal=1")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(seal(&case, &mut tx, &all).await.is_err());
    sqlx::query("INSERT INTO whatsapp_export_parts SELECT plan_id,1,?,account_id,chat_id FROM whatsapp_export_parts WHERE ordinal=0")
        .bind(&ids[1]).execute(&mut *tx).await.unwrap();
    let sealed = seal(&case, &mut tx, &all).await.unwrap();
    assert!(
        matches!(&sealed.inventory.receipts[0].disposition, ExportDisposition::Sent { provider_ids, .. }
        if provider_ids == &["provider-first", "provider-second"])
    );
    assert_eq!(seal(&case, &mut tx, &all).await.unwrap(), sealed);
    tx.commit().await.unwrap();
    let reopened = Store::open(&case.db_path).await.unwrap();
    assert_eq!(
        reopened
            .whatsapp_reversal_inventory(&case.route.account_id, 7, 2)
            .await
            .unwrap(),
        sealed
    );
    assert!(reopened
        .whatsapp_reversal_inventory(&case.route.account_id, 7, 3)
        .await
        .is_err());
}

#[tokio::test]
async fn silent_and_unsent_are_explicit_and_partial_or_prepared_are_refused() {
    for mode in ["silent", "unsent", "partially_accepted", "prepared"] {
        let case = Case::new().await;
        open_cut(&case).await;
        let second = case
            .handle
            .register_automatic_reply_input(
                &case.credential,
                &case.producer,
                Uuid::new_v4(),
                "synthetic-second",
            )
            .await
            .unwrap()
            .input_id;
        let ids = case
            .handle
            .queue_whatsapp_export(
                &case.credential,
                &case.producer,
                &case.route,
                &source(&case),
                case.input,
                |_| {
                    if mode == "silent" {
                        Ok(ExportBody::Silent {
                            kind: Silence::NoReply,
                            cause: "source-no-reply".into(),
                        })
                    } else {
                        Ok(ExportBody::Output(vec![
                            group(case.input, "export-1", "first"),
                            group(second, "export-1#1", "second"),
                        ]))
                    }
                },
            )
            .await
            .unwrap();
        if mode == "partially_accepted" {
            finish_part(&case, &ids[0], "provider-first").await;
        }
        if mode == "prepared" {
            let _prepared = case.begin(&ids[0], None).await.unwrap();
        }
        let mut tx = fence(&case).await;
        let sealed = seal(&case, &mut tx, &coverage(&case)).await;
        match mode {
            "silent" => assert!(matches!(
                &sealed.unwrap().inventory.receipts[0].disposition,
                ExportDisposition::Silent {
                    terminal: Silence::NoReply,
                    ..
                }
            )),
            "unsent" => assert!(
                matches!(&sealed.unwrap().inventory.receipts[0].disposition, ExportDisposition::Unsent { adoption_ref } if adoption_ref == "durable-original")
            ),
            _ => assert!(matches!(sealed, Err(RuntimeStoreError::Conflict))),
        }
    }
}

#[tokio::test]
async fn empty_binding_is_sealed_with_explicit_coverage_and_policy_projection() {
    let case = Case::new().await;
    enroll(&case).await;
    open_cut(&case).await;
    let mut empty = coverage(&case);
    empty[0].exports.clear();
    let mut tx = fence(&case).await;
    // A caller cannot turn a nonempty frozen window into an empty one.
    assert!(seal(&case, &mut tx, &empty).await.is_err());
    let frozen: Vec<_> = empty
        .iter_mut()
        .map(|row| {
            row.source_digest = row
                .export_digest(i64::from(row.producer != "reply"))
                .unwrap();
            ProducerFence {
                binding_id: row.binding_id.clone(),
                producer: row.producer.clone(),
                through: row.through,
                source_digest: row.source_digest.clone(),
            }
        })
        .collect();
    let sealed = seal_whatsapp_reversal_in(
        &mut tx,
        &case.route.account_id,
        7,
        MANIFEST,
        2,
        &frozen,
        &empty,
    )
    .await
    .unwrap();
    assert!(sealed.inventory.receipts.is_empty());
    let policy = &sealed.inventory.policies[0];
    assert_eq!(policy.scope, case.route);
    assert_eq!(policy.binding_generation, 1);
    assert_eq!(policy.policy.revision, 1);
    assert!(policy.policy.settings.owner_only());
    tx.commit().await.unwrap();

    sqlx::raw_sql(
        "UPDATE whatsapp_sender_accounts SET owner_kind='core';
         UPDATE whatsapp_transport_accounts SET enabled=1,session_epoch='0000000000000000003';",
    )
    .execute(&case.store.pool)
    .await
    .unwrap();
    assert!(case
        .store
        .whatsapp_reversal_inventory(&case.route.account_id, 7, 2)
        .await
        .is_err());
}

/// D1 settles only what policy refused. Output still queued at the reversal is
/// never a silent receipt: a source Legacy cannot regenerate keeps the seal
/// refused.
#[tokio::test]
async fn a_policy_refusal_is_silent_but_queued_output_at_the_reversal_is_not() {
    for pending in [false, true] {
        let case = Case::new().await;
        open_cut(&case).await;
        let mut plain = source(&case);
        plain.adoption_ref = None;
        let ids = case
            .handle
            .queue_whatsapp_export(
                &case.credential,
                &case.producer,
                &case.route,
                &plain,
                case.input,
                |_| {
                    Ok(ExportBody::Output(vec![group(
                        case.input, "export-1", "first",
                    )]))
                },
            )
            .await
            .unwrap();
        let mut tx = fence(&case).await;
        if pending {
            sqlx::query(
                "UPDATE whatsapp_export_plans SET plan_json=json_set(plan_json,'$.pending_at_reversal',json('true'))",
            )
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        sqlx::query("UPDATE whatsapp_sends SET state='refused' WHERE send_id=?")
            .bind(&ids[0])
            .execute(&mut *tx)
            .await
            .unwrap();
        let sealed = seal(&case, &mut tx, &coverage(&case)).await;
        if pending {
            assert!(
                matches!(sealed, Err(RuntimeStoreError::Conflict)),
                "{sealed:?}"
            );
        } else {
            assert!(matches!(
                &sealed.unwrap().inventory.receipts[0].disposition,
                ExportDisposition::Silent {
                    terminal: Silence::Suppressed,
                    ..
                }
            ));
        }
    }
}

/// An MCP-delegated reply is planned under an open cut and queues nothing for
/// a managed binding outside it.
#[tokio::test]
async fn a_delegated_reply_is_planned_under_the_cut_and_refused_when_managed_without_one() {
    use super::super::plan::{delegated_gate_in, plan_delegated_send_in, DelegatedGate};
    use super::super::policy::binding_in;
    let case = Case::new().await;
    // Unmanaged and no cut: the plain send.
    let mut tx = case.store.begin_writer().await.unwrap();
    let row = binding_in(&mut tx, &case.route).await.unwrap();
    assert!(matches!(
        delegated_gate_in(&mut tx, &row).await.unwrap(),
        DelegatedGate::Plain
    ));
    drop(tx);
    // A policy without a cut: refused, never unplanned.
    enroll(&case).await;
    let mut tx = case.store.begin_writer().await.unwrap();
    let row = binding_in(&mut tx, &case.route).await.unwrap();
    assert!(matches!(
        delegated_gate_in(&mut tx, &row).await.unwrap(),
        DelegatedGate::Refused
    ));
    drop(tx);
    // Under the open cut: planned, and the plan maps the send.
    open_cut(&case).await;
    let mut tx = case.store.begin_writer().await.unwrap();
    let row = binding_in(&mut tx, &case.route).await.unwrap();
    assert!(matches!(
        delegated_gate_in(&mut tx, &row).await.unwrap(),
        DelegatedGate::Planned
    ));
    drop(tx);
    let ids = case
        .handle
        .queue_whatsapp_export(
            &case.credential,
            &case.producer,
            &case.route,
            &source(&case),
            case.input,
            |_| {
                Ok(ExportBody::Output(vec![group(
                    case.input, "export-1", "seed",
                )]))
            },
        )
        .await
        .unwrap();
    let mut tx = case.store.begin_writer().await.unwrap();
    // The send is already mapped to a plan: the part row is unique per send,
    // so the helper cannot plan it a second time.
    let again = plan_delegated_send_in(
        &mut tx,
        &row,
        case.input,
        &ids[0],
        "export-1",
        r#"{"type":"message","text":"seed"}"#,
    )
    .await;
    assert!(again.is_err(), "a send is planned at most once");
}

/// The full MCP-delegated acceptance path (`delegated::accepted`): planned
/// under an open cut, refused for a managed binding outside any cut, and the
/// plain send for an unmanaged one.
#[tokio::test]
async fn a_delegated_acceptance_is_planned_under_the_cut_or_refused_when_managed() {
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::Connection;
    for mode in ["plain", "managed_without_cut", "planned"] {
        let case = Case::new().await;
        match mode {
            "managed_without_cut" => enroll(&case).await,
            "planned" => {
                enroll(&case).await;
                let mut tx = case.store.begin_writer().await.unwrap();
                open_whatsapp_export_cut_in(
                    &mut tx,
                    &case.route.account_id,
                    7,
                    MANIFEST,
                    &[ExportCohort {
                        route: case.route.clone(),
                        legacy_thread: "v1-thread".into(),
                        producer_starts: [
                            ("legacy_outbox".into(), 1),
                            ("legacy_rediscovery".into(), 0),
                            ("core".into(), 0),
                        ]
                        .into(),
                    }],
                )
                .await
                .unwrap();
                tx.commit().await.unwrap();
            }
            _ => {}
        }
        // The delegated run, grant and input the acceptance reads.
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&case.db_path)
                .foreign_keys(false),
        )
        .await
        .unwrap();
        let route = sqlx::query(
            "SELECT context_id,incarnation_id,owner_id,conversation_id,permission_revision
             FROM automatic_reply_routes WHERE id=?",
        )
        .bind(case.producer.route_id().to_string())
        .fetch_one(&mut db)
        .await
        .unwrap();
        let owner: String = route.get("owner_id");
        let conversation: String = route.get("conversation_id");
        let revision: i64 = route.get("permission_revision");
        sqlx::query(
            "INSERT INTO delegated_agent_grants(grant_id,owner_id,agent_id,client_id,client_name,
               issuer,auth_method,observe,reply,message,whatsapp_read,origin,created_at_ms,expires_at_ms)
             VALUES('grant-1',?,'agent','client','Client','orkestr','orkestr-oauth','\"all\"','\"all\"',
               '\"all\"','[]','consent',1,32503680000000)",
        )
        .bind(&owner)
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO production_runs(id,context_id,incarnation_id,owner_id,conversation_id,session_id,
               native_session_id,provider_kind,binding_generation,message_id,event_id,scope_sequence,
               claim_generation,request_key,input_digest,lease_generation,dispatch_fence,lease_deadline_ms,
               attempt,state,dispatch_state)
             VALUES('run-1',?,?,?,?,'session-1','native-1','codex',1,'message-1','event-1',1,1,'key-1',
               'digest-1',1,1,0,1,'starting','quarantined')",
        )
        .bind(route.get::<&str, _>("context_id"))
        .bind(route.get::<&str, _>("incarnation_id"))
        .bind(&owner)
        .bind(&conversation)
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE automatic_reply_inputs SET source_namespace='b9e8a836-4197-4a2b-9533-645cfedd180a',
               source_identity='message-1',provenance_json=?",
        )
        .bind(
            json!({"grant":"grant-1","permissionRevision":revision,
                   "binding":"fixture-binding","bindingGeneration":1})
            .to_string(),
        )
        .execute(&mut db)
        .await
        .unwrap();
        let mut tx = case.store.begin_writer().await.unwrap();
        super::super::delegated::accepted(
            &mut tx,
            &owner,
            &conversation,
            "run-1",
            "effect-1",
            "hello",
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let sends: i64 = sqlx::query_scalar("SELECT count(*) FROM whatsapp_sends")
            .fetch_one(&mut db)
            .await
            .unwrap();
        let plans: i64 =
            sqlx::query_scalar("SELECT count(*) FROM whatsapp_export_plans WHERE producer='core'")
                .fetch_one(&mut db)
                .await
                .unwrap();
        let mapped: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM whatsapp_export_parts m JOIN whatsapp_sends s USING(send_id)
             WHERE s.source_effect_id LIKE 'delegated-%'",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        match mode {
            "plain" => assert_eq!((sends, plans, mapped), (1, 0, 0), "{mode}"),
            "managed_without_cut" => assert_eq!((sends, plans, mapped), (0, 0, 0), "{mode}"),
            _ => assert_eq!((sends, plans, mapped), (1, 1, 1), "{mode}"),
        }
    }
}

#[tokio::test]
async fn a_presentation_edit_keeps_the_rest_and_loses_no_queued_send() {
    let case = Case::new().await;
    let (owner, _) = case
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap();
    let conversation = case
        .store
        .whatsapp_egress_route_scope(&case.route.binding_id)
        .await
        .unwrap()
        .unwrap()
        .2;
    let conversation = orkestr_v2_contracts::ConversationId(conversation.parse().unwrap());
    let browser = "browser:presentation-fixture";
    case.store.save_session(browser, &owner).await.unwrap();
    let edit = PresentationEdit {
        footer_suppressed: true,
        reply_prefix: Some("fixture:".into()),
        work_notices: false,
    };
    let correct = |session, revision| {
        case.store
            .correct_whatsapp_presentation(session, &conversation, revision, &edit)
    };
    // Without an enrolled policy there is no switch point to keep.
    assert_eq!(
        correct(browser, 0).await,
        Err(PresentationRefusal::NotFound)
    );

    let mut settings = EgressSettings {
        owner_only_verified: true,
        progress_updates: true,
        deep_heartbeat: true,
        work_notices: true,
        ..EgressSettings::default()
    };
    settings.presentation.goal_footer_default = true;
    settings.presentation.switched_sequence = 3;
    settings.presentation.switched_ms = 5;
    let mut tx = case.store.begin_writer().await.unwrap();
    enroll_whatsapp_egress_policy_in(&mut tx, &case.route, 1, &settings, MANIFEST)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    open_cut(&case).await;
    let queued = case
        .handle
        .queue_whatsapp_export(
            &case.credential,
            &case.producer,
            &case.route,
            &source(&case),
            case.input,
            |_| {
                Ok(ExportBody::Output(vec![group(
                    case.input, "export-1", "queued",
                )]))
            },
        )
        .await
        .unwrap();
    let state = |state: &'static str| {
        sqlx::query("UPDATE whatsapp_sends SET state=?,retry_at_ms=NULL WHERE send_id=?")
            .bind(state)
            .bind(&queued[0])
            .execute(&case.store.pool)
    };
    assert_eq!(
        correct(browser, 1).await,
        Err(PresentationRefusal::SendOpen)
    );
    let kept: String = sqlx::query_scalar("SELECT state FROM whatsapp_sends WHERE send_id=?")
        .bind(&queued[0])
        .fetch_one(&case.store.pool)
        .await
        .unwrap();
    assert_eq!(kept, "queued");
    state("refused").await.unwrap();

    // Another owner's session finds no such chat.
    let other = Uuid::new_v4();
    let mut connection = case.store.pool.acquire().await.unwrap();
    // Setup allows one owner; only this fixture connection skips that check.
    for sql in [
        "PRAGMA ignore_check_constraints=ON",
        "INSERT INTO owners(id,username,password_hash,singleton)
         VALUES(?,'synthetic-second-owner','synthetic-hash',2)",
        "PRAGMA ignore_check_constraints=OFF",
    ] {
        let query = sqlx::query(sql);
        let query = if sql.starts_with("INSERT") {
            query.bind(other.to_string())
        } else {
            query
        };
        query.execute(&mut *connection).await.unwrap();
    }
    drop(connection);
    let stranger = "browser:presentation-stranger";
    case.store
        .save_session(stranger, &orkestr_v2_contracts::OwnerId(other))
        .await
        .unwrap();
    assert_eq!(
        correct(stranger, 1).await,
        Err(PresentationRefusal::NotFound)
    );
    assert_eq!(
        correct(&case.credential, 1).await,
        Err(PresentationRefusal::Unauthorized)
    );
    assert_eq!(
        correct(browser, 2).await,
        Err(PresentationRefusal::RevisionChanged)
    );

    let shown = correct(browser, 1).await.unwrap();
    assert_eq!((shown.revision, shown.owner_only), (2, true));
    settings.presentation.footer_suppressed = true;
    settings.presentation.reply_prefix = Some("fixture:".into());
    settings.work_notices = false;
    let stored = case
        .store
        .whatsapp_egress_policy(&case.route)
        .await
        .unwrap();
    assert_eq!((stored.revision, stored.settings), (2, settings));
}

/// Archiving never leaves half a reply behind: an export with one sent and one
/// refused part cannot be sealed, and that blocks the account's next cut.
#[tokio::test]
async fn archiving_waits_for_a_partly_sent_reply_and_the_export_seals() {
    use crate::archive_conflicts::*;
    use crate::conversation_resources::ResourceError;
    use orkestr_v2_contracts::{ConversationId, OwnerId};
    for mode in ["queued", "sent", "link off", "at the leaf", "unconfirmed"] {
        let case = Case::new().await;
        open_cut(&case).await;
        let second = case
            .handle
            .register_automatic_reply_input(
                &case.credential,
                &case.producer,
                Uuid::new_v4(),
                "synthetic-second",
            )
            .await
            .unwrap()
            .input_id;
        let ids = case
            .handle
            .queue_whatsapp_export(
                &case.credential,
                &case.producer,
                &case.route,
                &source(&case),
                case.input,
                |_| {
                    Ok(ExportBody::Output(vec![
                        group(case.input, "export-1", "first"),
                        group(second, "export-1#1", "second"),
                    ]))
                },
            )
            .await
            .unwrap();
        let (owner, conversation): (String, String) =
            sqlx::query_as("SELECT owner_id,conversation_id FROM whatsapp_ingress_bindings")
                .fetch_one(&case.store.pool)
                .await
                .unwrap();
        let owner = OwnerId(owner.parse().unwrap());
        let conversation = ConversationId(conversation.parse().unwrap());
        let archive = || {
            case.store
                .archive_conversation(&case.credential, &owner, &conversation)
        };
        let run = |sql: &'static str| sqlx::query(sql).execute(&case.store.pool);
        let refused = |code| Err(ResourceError::Conflict(code));
        match mode {
            "queued" => {}
            "sent" => {
                finish_part(&case, &ids[0], "provider-first").await;
                assert_eq!(archive().await, refused(REPLY_SENDING));
                run("UPDATE whatsapp_transport_accounts SET session_active=0")
                    .await
                    .unwrap();
                assert_eq!(archive().await, refused(REPLY_DISCONNECTED));
                run("UPDATE whatsapp_transport_accounts SET session_active=1")
                    .await
                    .unwrap();
                run("UPDATE whatsapp_sends SET created_ms=0,updated_ms=1")
                    .await
                    .unwrap();
                assert_eq!(archive().await, refused(REPLY_HELD));
                finish_part(&case, &ids[1], "provider-second").await;
            }
            // Somebody else had switched the link off in the middle of a reply.
            "link off" => {
                finish_part(&case, &ids[0], "provider-first").await;
                run("UPDATE whatsapp_ingress_bindings SET state='paused'")
                    .await
                    .unwrap();
                assert_eq!(archive().await, refused(REPLY_HELD));
                assert_eq!(case.state(&ids[1]).await, "queued");
                run("UPDATE whatsapp_ingress_bindings SET state='enabled'")
                    .await
                    .unwrap();
                finish_part(&case, &ids[1], "provider-second").await;
            }
            _ => {
                let pending = case.begin(&ids[0], None).await.unwrap();
                case.send(pending, &mut Vec::new()).await.unwrap();
                assert_eq!(archive().await, refused(REPLY_SENDING));
                if mode == "at the leaf" {
                    continue;
                }
                // Nobody confirms the first part: after its hold the second
                // goes out, and the archive no longer waits.
                run("UPDATE whatsapp_sends SET created_ms=0,updated_ms=1 WHERE state='in_flight'")
                    .await
                    .unwrap();
                case.store.release_due_whatsapp_unknowns().await.unwrap();
                assert_eq!(case.state(&ids[0]).await, "terminal_unknown");
                assert!(archive().await.is_err());
                finish_part(&case, &ids[1], "provider-second").await;
                archive().await.unwrap();
                continue;
            }
        }
        assert!(archive().await.unwrap().archived, "{mode}");
        let mut tx = fence(&case).await;
        let sealed = seal(&case, &mut tx, &coverage(&case)).await.unwrap();
        let disposition = &sealed.inventory.receipts[0].disposition;
        assert!(
            match mode {
                "sent" | "link off" => matches!(disposition, ExportDisposition::Sent { .. }),
                _ => matches!(disposition, ExportDisposition::Unsent { .. }),
            },
            "{mode}: {disposition:?}"
        );
    }
}
