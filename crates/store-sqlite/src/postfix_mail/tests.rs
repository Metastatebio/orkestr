use super::*;
use uuid::Uuid;

fn delivery() -> Delivery<'static> {
    Delivery {
        delivery_key: "fixture-queue-recipient-digest",
        dedupe_key: "fixture-mailbox-message",
        queue_id: "10D1EDF00D",
        smtp_sender: "",
        recipient: "target@example.test",
        original_recipient: "alias@example.test",
        route: "target@example.test",
        mailbox_id: "fixture-mailbox",
        owner_id: "fixture-owner",
        attachment_count: 1,
    }
}

#[tokio::test]
async fn legacy_lost_reply_keeps_custody_and_reversal_reuses_the_receipt() {
    let dir = std::env::temp_dir().join(format!("postfix-mail-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("core.sqlite3");
    let store = crate::test_template::open(&path).await;
    let mail = delivery();
    assert_eq!(
        store
            .reserve_postfix_mail(&mail, Consumer::Legacy)
            .await
            .unwrap(),
        Reservation::Pending(Consumer::Legacy)
    );
    store.close().await;

    let store = Store::open(&path).await.unwrap();
    assert!(store.postfix_mail_route_pending(mail.route).await.unwrap());
    assert_eq!(
        store
            .reserve_postfix_mail(&mail, Consumer::Rust)
            .await
            .unwrap(),
        Reservation::Pending(Consumer::Legacy)
    );
    assert!(matches!(
        store
            .accept_postfix_mail(mail.delivery_key, Consumer::Rust, Some("{}"))
            .await,
        Err(StoreError::Conflict)
    ));
    store
        .accept_postfix_mail(mail.delivery_key, Consumer::Legacy, None)
        .await
        .unwrap();
    store.close().await;

    let store = Store::open(&path).await.unwrap();
    assert!(!store.postfix_mail_route_pending(mail.route).await.unwrap());
    let duplicate = Delivery {
        delivery_key: "another-delivery-key",
        queue_id: "10D1EDF00E",
        ..mail
    };
    assert_eq!(
        store
            .reserve_postfix_mail(&duplicate, Consumer::Rust)
            .await
            .unwrap(),
        Reservation::Accepted(Consumer::Legacy)
    );
    let row: (i64, String, String, String, String, String) = sqlx::query_as(
        "SELECT count(*), queue_id, smtp_sender, original_recipient, owner_id, attachment_policy
           FROM postfix_mail_acceptance",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            1,
            "10D1EDF00D".into(),
            "".into(),
            "alias@example.test".into(),
            "fixture-owner".into(),
            "quarantined".into()
        )
    );
    store.close().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn concurrent_consumers_share_one_reservation_and_binding_changes_conflict() {
    let dir = std::env::temp_dir().join(format!("postfix-mail-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let store = crate::test_template::open(&dir.join("core.sqlite3")).await;
    let mail = delivery();
    let (left, right) = tokio::join!(
        store.reserve_postfix_mail(&mail, Consumer::Legacy),
        store.reserve_postfix_mail(&mail, Consumer::Rust)
    );
    assert_eq!(left.unwrap(), right.unwrap());

    let parallel_message = Delivery {
        delivery_key: "other-queue-entry",
        ..delivery()
    };
    assert!(matches!(
        store
            .reserve_postfix_mail(&parallel_message, Consumer::Rust)
            .await,
        Err(StoreError::Conflict)
    ));
    let changed_envelope = Delivery {
        smtp_sender: "other@example.test",
        ..delivery()
    };
    assert!(matches!(
        store
            .reserve_postfix_mail(&changed_envelope, Consumer::Rust)
            .await,
        Err(StoreError::Conflict)
    ));

    let changed = Delivery {
        dedupe_key: "second-mailbox-message",
        owner_id: "other-owner",
        ..mail
    };
    assert!(matches!(
        store.reserve_postfix_mail(&changed, Consumer::Rust).await,
        Err(StoreError::Conflict)
    ));

    let rust_mail = Delivery {
        dedupe_key: "new-message",
        delivery_key: "new-delivery",
        queue_id: "NEWQUEUE",
        attachment_count: 0,
        ..delivery()
    };
    assert_eq!(
        store
            .reserve_postfix_mail(&rust_mail, Consumer::Rust)
            .await
            .unwrap(),
        Reservation::Pending(Consumer::Rust)
    );
    let projection = r#"{"subject":"synthetic"}"#;
    store
        .accept_postfix_mail(rust_mail.delivery_key, Consumer::Rust, Some(projection))
        .await
        .unwrap();
    assert_eq!(
        store
            .reserve_postfix_mail(&rust_mail, Consumer::Legacy)
            .await
            .unwrap(),
        Reservation::Accepted(Consumer::Rust)
    );
    let saved: (String, String) = sqlx::query_as(
        "SELECT reader_message, attachment_policy FROM postfix_mail_acceptance WHERE delivery_key = ?",
    )
    .bind(rust_mail.delivery_key)
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(saved, (projection.into(), "none".into()));
    store.close().await;
    std::fs::remove_dir_all(dir).unwrap();
}
