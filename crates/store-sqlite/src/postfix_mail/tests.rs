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
        Reservation::Pending {
            consumer: Consumer::Legacy,
            attachment_policy: AttachmentPolicy::Quarantined,
        }
    );
    store.close().await;

    let store = Store::open(&path).await.unwrap();
    assert!(store.postfix_mail_route_pending(mail.route).await.unwrap());
    assert_eq!(
        store
            .reserve_postfix_mail(&mail, Consumer::Rust)
            .await
            .unwrap(),
        Reservation::Pending {
            consumer: Consumer::Legacy,
            attachment_policy: AttachmentPolicy::Quarantined,
        }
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
        Reservation::Pending {
            consumer: Consumer::Rust,
            attachment_policy: AttachmentPolicy::None,
        }
    );
    let projection = r#"{
        "subject": "synthetic",
        "from": "sender@example.test",
        "dateMs": 1700000000000,
        "messageRef": "0123456789abcdef01234567"
    }"#;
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
        "SELECT json_remove(reader_message, '$.rawAcceptedAt'), attachment_policy
           FROM postfix_mail_acceptance WHERE delivery_key = ?
             AND json_type(reader_message, '$.rawAcceptedAt') = 'integer'",
    )
    .bind(rust_mail.delivery_key)
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(
        saved,
        (
            concat!(
                r#"{"messageRef":"0123456789abcdef01234567","dateMs":1700000000000,"#,
                r#""from":"sender@example.test","subject":"synthetic"}"#
            )
            .into(),
            "none".into()
        )
    );
    store.close().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn rust_receipt_rejects_body_and_attachment_content_without_accepting_custody() {
    let dir = std::env::temp_dir().join(format!("postfix-mail-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let store = crate::test_template::open(&dir.join("core.sqlite3")).await;
    let mail = delivery();
    assert_eq!(
        store
            .reserve_postfix_mail(&mail, Consumer::Rust)
            .await
            .unwrap(),
        Reservation::Pending {
            consumer: Consumer::Rust,
            attachment_policy: AttachmentPolicy::Quarantined,
        }
    );

    for projection in [
        r#"{"subject":"synthetic","body":"synthetic message body","attachments":[{"content":"aGVsbG8="}]}"#,
        r#"{"subject":"synthetic","text":"synthetic message body"}"#,
        r#"{"subject":"synthetic","attachments":[{"content":"aGVsbG8="}]}"#,
        r#"{"subject":{"attachment":"aGVsbG8="}}"#,
        r#"{"dateMs":"synthetic message body"}"#,
        r#"{"subject":"first","subject":"second"}"#,
        r#"["0123456789abcdef01234567",null,"sender@example.test","synthetic"]"#,
    ] {
        assert!(matches!(
            store
                .accept_postfix_mail(mail.delivery_key, Consumer::Rust, Some(projection))
                .await,
            Err(StoreError::Invalid)
        ));
    }

    let saved: (String, Option<String>, String) = sqlx::query_as(
        "SELECT state, reader_message, attachment_policy FROM postfix_mail_acceptance WHERE delivery_key = ?",
    )
    .bind(mail.delivery_key)
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(saved, ("pending".into(), None, "quarantined".into()));
    store
        .accept_postfix_mail(
            mail.delivery_key,
            Consumer::Rust,
            Some(r#"{"subject":"synthetic"}"#),
        )
        .await
        .unwrap();
    store.close().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reader_metadata_bounds_decoded_fields() {
    let subject = "📨".repeat(300);
    let sender = "📨".repeat(500);
    let metadata = serde_json::json!({"subject": subject, "from": sender});
    assert!(ReaderMetadata::canonical_json(&metadata.to_string()).is_ok());

    for metadata in [
        serde_json::json!({"subject": format!("{subject}a")}),
        serde_json::json!({"from": format!("{sender}a")}),
        serde_json::json!({"messageRef": "invalid"}),
        serde_json::json!({"subject": "first\nsecond"}),
    ] {
        assert!(matches!(
            ReaderMetadata::canonical_json(&metadata.to_string()),
            Err(StoreError::Invalid)
        ));
    }
}
