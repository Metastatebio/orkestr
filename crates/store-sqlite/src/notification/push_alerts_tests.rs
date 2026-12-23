use super::*;
use crate::conversation_resources::tests_settings::Case;

#[tokio::test]
async fn posts_are_read_in_order_from_a_place() {
    let case = Case::new().await;
    let chat = case.conversation("synthetic-posts").await;
    assert_eq!(case.store.last_post_row().await.unwrap(), 0);
    for (id, author) in [(1, "operator"), (2, "coordinator"), (3, "operator")] {
        sqlx::query(
            "INSERT INTO conversation_posts(id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
             VALUES(?1,?2,?3,?1,?4,'Synthetic','text',0,?5)",
        )
        .bind(format!("00000000-0000-4000-8000-00000000000{id}"))
        .bind(case.owner.to_string())
        .bind(chat.to_string())
        .bind(author)
        .bind(id * 10)
        .execute(&case.store.pool)
        .await
        .unwrap();
    }
    let posts = case.store.posts_after_row(0, 2).await.unwrap();
    let seen = |posts: &[StoredPost]| -> Vec<(i64, bool)> {
        posts.iter().map(|p| (p.created_ms, p.operator)).collect()
    };
    assert_eq!(seen(&posts), [(10, true), (20, false)]);
    assert_eq!(posts[0].conversation, chat);
    assert_eq!(posts[0].owner_id, case.owner.to_string());
    let rest = case.store.posts_after_row(posts[1].row, 2).await.unwrap();
    assert_eq!(seen(&rest), [(30, true)]);
    assert_eq!(case.store.last_post_row().await.unwrap(), rest[0].row);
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
             VALUES(?1,?2,'synthetic',?1,?3,?4,?5,'Title',1,1,1,CASE WHEN ?4='resolved' THEN 1 END,1)",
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
    let mut alerts = case.store.attention_alerts(&case.owner).await.unwrap();
    alerts.sort_by(|a, b| a.id.cmp(&b.id));
    let alert = |id: &str, critical| AlertAttention {
        id: id.into(),
        critical,
    };
    assert_eq!(alerts, [alert("action", false), alert("critical", true)]);
    assert!(case.store.push_owners().await.unwrap().is_empty());
    case.finish().await;
}
