//! Core-native egress sources queue posts and digests once, in order, and
//! only for a binding whose sender Core owns.
use super::fixture::Case;
use orkestr_v2_contracts::{ConversationPostAuthor, ConversationPostRequest, ConversationSettings};
use orkestr_v2_server::whatsapp_egress::{
    adapter_exports::{Audience, ExportIdentity},
    identity,
    sources::{Binding, RelaySettings},
};
use orkestr_v2_server::whatsapp_rendering::DebugFooter;
use orkestr_v2_store_sqlite::{whatsapp_egress::SendScope, PostListing};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};

fn binding<'a>(c: &'a Case, scope: SendScope) -> Binding<'a> {
    Binding {
        store: &c.store,
        producer_store: &c.bound,
        credential: &c.token,
        producer: &c.producer,
        scope,
        owner: c.owner.clone(),
        conversation: c.conversation.clone(),
        audience: Audience { scrub_paths: true },
        routine: false,
        goals_line: None,
        settings: ConversationSettings::defaults(c.conversation.clone()),
        agent: ExportIdentity::default(),
        relay: RelaySettings {
            reply_prefix: "fixture:".into(),
            limit: 40_000,
            append_debug_footer: false,
            footer_suppressed: false,
        },
        footer: DebugFooter::default(),
    }
}

fn send_scope(scope: &orkestr_v2_contracts::whatsapp_transport::Scope) -> SendScope {
    SendScope {
        binding_id: scope.binding_id.as_str().into(),
        account_id: scope.account_id.as_str().into(),
        chat_id: scope.chat_id.as_str().into(),
        chat_kind: "group".into(),
    }
}

async fn post(c: &Case, key: &str, author: ConversationPostAuthor, text: &str) -> uuid::Uuid {
    c.store
        .create_conversation_post(
            &c.token,
            &c.owner,
            &c.conversation,
            &ConversationPostRequest {
                request_key: key.into(),
                author,
                label: None,
                text: text.into(),
                provider: None,
                model: None,
                reasoning_effort: None,
                include_needs_you_footer: false,
            },
        )
        .await
        .unwrap()
        .post
        .id
}

async fn sends(c: &Case) -> Vec<(String, i64, String)> {
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let rows = sqlx::query_as(
        "SELECT source_effect_id,sequence,json_extract(action_json,'$.text') FROM whatsapp_sends ORDER BY sequence",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    rows
}

#[tokio::test]
async fn posts_queue_once_in_order_and_are_marked_delivered() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let first = post(
        &c,
        "first",
        ConversationPostAuthor::Coordinator,
        "Status: green.",
    )
    .await;
    let second = post(
        &c,
        "second",
        ConversationPostAuthor::Operator,
        "Disk at /var/lib/x/disk.img is 80% full.",
    )
    .await;
    let driver = binding(&c, scope);
    assert_eq!(driver.drive_posts().await.unwrap(), 2);
    let queued = sends(&c).await;
    let reply = |id: uuid::Uuid| identity::uuid5(identity::POST, &format!("reply:{id}"));
    assert_eq!(
        queued,
        vec![
            (
                format!("whatsapp-egress:post_coordinator:{}", reply(first)),
                1,
                "fixture: Status: green.".to_owned()
            ),
            (
                format!("whatsapp-egress:post_operator:{}", reply(second)),
                2,
                "fixture: Disk at disk.img (not attached) is 80% full.".to_owned()
            ),
        ]
    );
    let pending = c
        .store
        .conversation_posts(
            &c.token,
            &c.owner,
            &c.conversation,
            PostListing::Pending,
            20,
        )
        .await
        .unwrap();
    assert!(pending.is_empty());
    // A later pass finds nothing and queues nothing twice.
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    assert_eq!(sends(&c).await.len(), 2);
    c.cleanup().await;
}

#[tokio::test]
async fn adapter_served_binding_keeps_posts_and_digests_pending() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE whatsapp_sender_accounts SET owner_kind='legacy'")
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    post(
        &c,
        "kept",
        ConversationPostAuthor::Coordinator,
        "Kept for the adapter.",
    )
    .await;
    let driver = binding(&c, scope);
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    assert_eq!(driver.drive_digests().await.unwrap(), 0);
    assert!(sends(&c).await.is_empty());
    let pending = c
        .store
        .conversation_posts(
            &c.token,
            &c.owner,
            &c.conversation,
            PostListing::Pending,
            20,
        )
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    c.cleanup().await;
}
