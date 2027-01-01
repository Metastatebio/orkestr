//! The weekly goals overview: one message, also when WhatsApp was down and
//! Core restarted; none once its time is over.
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_weekly_overview_waits_for_whatsapp_and_lapses() {
    for lapsed in [false, true] {
        let h = Harness::with_manifest_policy(true).await;
        let route = h.start().await;
        wait_authority(&route).await;
        let (_, owner, conversation) = h
            .store
            .whatsapp_egress_route_scope(BINDING)
            .await
            .unwrap()
            .expect("egress binding");
        // Queued while no WhatsApp connection exists.
        let deadline = "strftime('%s','now')*1000+100000000";
        sqlx::query(&format!(
            "INSERT INTO conversation_posts
             (id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
             VALUES(?,?,?,'weekly-overview:2026-W53:'||({deadline}),'operator','Core',?,0,strftime('%s','now')*1000)"
        ))
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&owner)
        .bind(&conversation)
        .bind("*Goals this week*\nList: https://core.example.test/#ledger")
        .execute(&mut h.db().await)
        .await
        .unwrap();
        // A busy chat: more delivered posts than one page, all older.
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<120)
             INSERT INTO conversation_posts
             (id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms,delivered_ms)
             SELECT printf('00000000-0000-4000-8000-%012d',i),?,?,'busy-'||i,'operator','Core','Older',0,
             strftime('%s','now')*1000-60000,strftime('%s','now')*1000-50000 FROM n",
        )
        .bind(&owner)
        .bind(&conversation)
        .execute(&mut h.db().await)
        .await
        .unwrap();
        let (effect, text) = wait_send_text(&h, "Goals this week").await;
        assert!(effect.contains(":post_weekly_overview:"), "{effect}");
        assert!(text.contains("https://core.example.test/#ledger"), "{text}");
        route.shutdown().await;
        if lapsed {
            for sql in [
                "DROP TRIGGER conversation_posts_fixed",
                "UPDATE conversation_posts SET request_key='weekly-overview:2026-W53:1000000000000'
                 WHERE request_key LIKE 'weekly-%'",
            ] {
                sqlx::query(sql).execute(&mut h.db().await).await.unwrap();
            }
        }
        let route = h.start().await;
        wait_authority(&route).await;
        let (mut leaf, _) = h.connect().await;
        if lapsed {
            until(&h, "refused", 1).await;
        } else {
            let send = next_send(&mut leaf).await;
            assert!(send.to_string().contains("Goals this week"), "{send}");
        }
        quiet(&mut leaf, 600).await;
        drop(leaf);
        route.shutdown().await;
    }
}

/// The binder finds a question's number in the sent text as Core wrote it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daily_list_keeps_its_numbered_lines_on_whatsapp() {
    let h = Harness::with_manifest_policy(true).await;
    let route = h.start().await;
    wait_authority(&route).await;
    let (_, owner, conversation) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .expect("egress binding");
    let list = "*Waiting for you*\n\n137 \u{b7} Synthetic chat: Which value? a) One / b) Two\n\n138 \u{b7} Other: _Why_ 5 * 3?\n\nPut the number in front of your answer.";
    sqlx::query(
        "INSERT INTO conversation_posts
         (id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
         VALUES(?,?,?,'weekly-overview:needs-you:2027-01-01:'||(strftime('%s','now')*1000+100000000),'operator','Core',?,0,strftime('%s','now')*1000)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&owner)
    .bind(&conversation)
    .bind(list)
    .execute(&mut h.db().await)
    .await
    .unwrap();
    let (effect, text) = wait_send_text(&h, "Waiting for you").await;
    assert!(
        effect.starts_with("whatsapp-egress:post_weekly_overview:"),
        "{effect}"
    );
    for start in ["137 \u{b7} Synthetic chat", "138 \u{b7} Other"] {
        assert!(text.contains(&format!("\n\n{start}")), "{text}");
    }
    route.shutdown().await;
}
