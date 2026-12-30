use super::*;
use crate::conversation_resources::tests_settings::Case;
use std::time::Duration;

#[tokio::test]
async fn approval_poll_uses_the_pending_index() {
    let case = Case::new().await;
    let plan = sqlx::query(&format!("EXPLAIN QUERY PLAN {PENDING_APPROVALS_AFTER}"))
        .bind(i64::MIN)
        .bind("")
        .bind(now_ms())
        .bind(20)
        .fetch_all(&case.store.pool)
        .await
        .unwrap();
    let details: Vec<String> = plan.iter().map(|row| row.get("detail")).collect();
    assert!(
        details
            .iter()
            .any(|detail| detail.contains("USING INDEX restricted_approvals_pending_scan")),
        "{details:?}"
    );
    assert!(
        !details.iter().any(|detail| detail.contains("TEMP B-TREE")),
        "{details:?}"
    );
    case.finish().await;
}

/// A stored restricted conversation with one approval that still waits.
async fn live_approval(case: &Case) -> String {
    let (id, conversation) = (Uuid::new_v4().to_string(), case.conversation.to_string());
    sqlx::query("INSERT INTO restricted_threads(conversation_id,owner_id,enabled,revision,policy_json,session_id,updated_at_ms) VALUES(?,?,1,1,'{}','synthetic-session',1)")
        .bind(&conversation)
        .bind(case.owner.to_string())
        .execute(&case.store.pool)
        .await
        .unwrap();
    let audit = sqlx::query("INSERT INTO restricted_audit(conversation_id,session_id,at_ms,action,request_json,decision,decider) VALUES(?,'synthetic-session',1,'send_message','{}','ask','policy')")
        .bind(&conversation)
        .execute(&case.store.pool)
        .await
        .unwrap()
        .last_insert_rowid();
    sqlx::query("INSERT INTO restricted_approvals(id,conversation_id,session_id,audit_id,action,summary,state,created_at_ms,expires_at_ms) VALUES(?,?,'synthetic-session',?,'send_message','Synthetic action','pending',?,?)")
        .bind(&id)
        .bind(&conversation)
        .bind(audit)
        .bind(now_ms())
        .bind(now_ms() + 600_000)
        .execute(&case.store.pool)
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn a_restricted_conversation_stays_one() {
    let case = Case::new().await;
    let restricted = || case.store.is_restricted_conversation(&case.conversation);
    assert!(!restricted().await.unwrap());
    live_approval(&case).await;
    assert!(restricted().await.unwrap());
    case.finish().await;
}

#[tokio::test]
async fn approval_expiring_at_poll_time_is_filtered_out_without_waiting_for_a_writer() {
    let case = Case::new().await;
    let expired = live_approval(&case).await;
    let now = now_ms();
    sqlx::query("UPDATE restricted_approvals SET expires_at_ms=? WHERE id=?")
        .bind(now)
        .bind(&expired)
        .execute(&case.store.pool)
        .await
        .unwrap();

    let writer = case.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let pending = tokio::time::timeout(
        Duration::from_secs(2),
        case.store.pending_approvals_after_at(None, 20, now),
    )
    .await
    .expect("the poll must finish while the writer holds its lock")
    .unwrap();
    assert!(pending.is_empty());
    writer.rollback().await.unwrap();
    assert!(!case
        .store
        .restricted_approval_pending(&expired)
        .await
        .unwrap());
    assert!(case
        .store
        .owner_pending_approvals(&case.owner, 20)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        case.count("SELECT count(*) FROM restricted_approvals WHERE state='pending'")
            .await,
        1
    );
    case.finish().await;
}

#[tokio::test]
async fn approval_poll_and_needs_you_return_a_live_approval() {
    let case = Case::new().await;
    let live = live_approval(&case).await;
    let pending = case.store.pending_approvals_after(None, 20).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, live);
    assert!(case.store.restricted_approval_pending(&live).await.unwrap());
    assert_eq!(
        case.store
            .owner_pending_approvals(&case.owner, 20)
            .await
            .unwrap(),
        pending
    );
    case.finish().await;
}
