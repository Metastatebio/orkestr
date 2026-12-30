use super::*;

#[tokio::test]
async fn the_thread_reads_open_waits_and_requests_without_side_effects() {
    let lab = Lab::new().await;
    let task = lab.task("notes").await;
    let upstream = lab.task("data").await;
    lab.agent("outcome", record(task, "data", Some(upstream)))
        .await
        .unwrap();
    lab.agent("wait", wait(task, lab_now() + 3_600_000))
        .await
        .unwrap();
    lab.agent("fact", record(upstream, "fact", None))
        .await
        .unwrap();
    lab.agent("satisfied", satisfy(upstream, "fact"))
        .await
        .unwrap();
    let request = lab
        .open("owner-input", ask("missing-number", Some(task)))
        .await;
    let writes = lab.count("SELECT count(*) FROM ledger_events").await;

    let detail = dependencies(&lab).await;
    assert_eq!(detail.total, 3, "the satisfied one is over");
    assert_eq!(detail.blockers, BlockerKnowledge::Waiting);
    assert!(detail.rows.iter().any(|row| matches!(row.source,
        WorkDependencySource::Request { id, blocking: true, .. } if id == request.id)));
    assert!(detail.rows.iter().any(|row| matches!(&row.source,
        WorkDependencySource::M2 { dependency } if dependency.kind == DependencyKind::ScheduledTime)));
    assert!(detail.rows.iter().any(|row| matches!(&row.source,
        WorkDependencySource::M2 { dependency } if dependency.upstream_task_id == Some(upstream))));
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_events").await,
        writes
    );
    lab.finish().await;
}

#[tokio::test]
async fn thread_asks_need_an_exact_receipt_and_remain_inferred() {
    let lab = Lab::new().await;
    let task = lab.task("notes").await;
    let target = lab.case.conversation("Synthetic-target-thread").await;
    lab.case.thread_ask(&lab.c, &target).await.unwrap();
    let id: String = sqlx::query_scalar("SELECT id FROM thread_asks WHERE owner_id=?")
        .bind(lab.case.owner().to_string())
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
    let subject = task_subject(task);
    let record = |reference| {
        LedgerCommand::WorkEvidenceRecord(WorkEvidenceRecord {
            subject,
            expected_revision: 1,
            evidence: evidence(WorkEvidenceKind::ThreadAsk, reference),
        })
    };
    let before = dependencies(&lab).await;
    assert_eq!(before.total, 0);
    assert_eq!(before.blockers, BlockerKnowledge::Unknown);
    assert_eq!(
        lab.agent("wrong-ask", record(Uuid::new_v4().to_string()))
            .await,
        Err(ResourceError::NotFound)
    );
    let attach = lab.agent("exact-ask", record(id.clone())).await.unwrap();
    let row = dependencies(&lab).await;
    assert_eq!(row.total, 1);
    assert_eq!(row.blockers, BlockerKnowledge::Unknown);
    assert!(row.rows[0].inferred);
    assert_eq!(
        row.rows[0].evidence[0].id,
        attach.work.unwrap().evidence_id.unwrap()
    );
    assert!(
        matches!(&row.rows[0].source, WorkDependencySource::ThreadAsk { id: ask_id, .. }
        if ask_id.to_string() == id)
    );
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_dependencies").await,
        0
    );
    lab.finish().await;
}

#[tokio::test]
async fn thread_dependency_totals_include_rows_past_the_preview_cap() {
    let lab = Lab::new().await;
    let task = lab.task("notes").await;
    for idx in 0..7 {
        let key = format!("condition-{idx}");
        lab.agent(&key, record(task, &key, None)).await.unwrap();
    }
    let shown = dependencies(&lab).await;
    assert_eq!(shown.total, 7);
    assert_eq!(shown.rows.len(), 4);
    assert!(shown.rows_truncated);
    lab.finish().await;
}

#[tokio::test]
async fn dependencies_and_evidence_refuse_existing_foreign_rows() {
    let lab = Lab::new().await;
    let task = lab.task("notes").await;
    let owner = Uuid::new_v4().to_string();
    let other_conversation = Uuid::new_v4().to_string();
    let other_task = Uuid::new_v4().to_string();
    // This fixture alone relaxes the singleton constraint to exercise a
    // different owner in the same store. Foreign keys remain enforced.
    let mut tx = lab
        .store()
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    sqlx::query("PRAGMA ignore_check_constraints=ON")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO owners(id,username,password_hash,singleton) VALUES(?,'test-other','synthetic',2)")
        .bind(&owner).execute(&mut *tx).await.unwrap();
    sqlx::query("PRAGMA ignore_check_constraints=OFF")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO conversations(id,owner_id) VALUES(?,?)")
        .bind(&other_conversation)
        .bind(&owner)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO ledger_tasks(id,owner_id,conversation_id,number,task_key,title,outcome,
      acceptance,lifecycle,control,priority,revision,created_by,created_ms,updated_ms)
      VALUES(?,?,?,1,'key','Foreign task','Outcome','Result','active','enabled',1,1,'agent',1,1)",
    )
    .bind(&other_task)
    .bind(&owner)
    .bind(&other_conversation)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let id = LedgerTaskId(Uuid::parse_str(&other_task).unwrap());
    let entry = LedgerCommand::WorkEvidenceRecord(WorkEvidenceRecord {
        subject: task_subject(task),
        expected_revision: 1,
        evidence: evidence(WorkEvidenceKind::Task, other_task),
    });
    assert_eq!(
        lab.owner("cross-owner", entry).await,
        Err(ResourceError::NotFound)
    );
    assert_eq!(
        lab.agent("foreign-dependency", record(task, "cross-owner", Some(id)))
            .await,
        Err(ResourceError::NotFound)
    );
    lab.finish().await;
}
