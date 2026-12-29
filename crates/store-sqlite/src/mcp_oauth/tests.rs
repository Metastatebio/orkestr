use super::*;
use uuid::Uuid;

const RESOURCE: &str = "https://app.example.test/mcp";
// 2026-12-19T00:00:00Z
const NOW: i64 = 1_797_638_400_000;

async fn store() -> (Store, String) {
    let dir = std::env::temp_dir().join(format!("mcp-oauth-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let store = crate::test_template::open(&dir.join("core.sqlite3")).await;
    store
        .setup("synthetic-owner", "synthetic-hash")
        .await
        .unwrap();
    let owner = store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap()
        .0;
    (store, owner.to_string())
}

fn scopes(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn grant(owner: &str, client_id: &str) -> Grant {
    let agent_id = agent_id_for_client(client_id);
    Grant {
        grant_id: grant_id_for_agent(&agent_id),
        owner_id: owner.into(),
        agent_id,
        client_id: client_id.into(),
        client_name: "Fixture assistant".into(),
        observe: Permission::All,
        reply: Permission::All,
        message: Permission::All,
        files: FilePermission::None,
        whatsapp_read: vec![],
        created_at_ms: NOW,
    }
}

fn code_for(grant: &Grant, scopes: Vec<String>) -> CodeRecord {
    CodeRecord {
        client_id: grant.client_id.clone(),
        grant_id: grant.grant_id.clone(),
        redirect_uri: "https://client.example.test/callback".into(),
        code_challenge: "c".repeat(43),
        resource: RESOURCE.into(),
        scopes,
    }
}

async fn stored_values(store: &Store) -> String {
    let mut text = String::new();
    for table in [
        "mcp_oauth_clients",
        "delegated_agent_grants",
        "mcp_oauth_codes",
        "mcp_oauth_tokens",
        "mcp_oauth_consents",
    ] {
        let columns: Vec<String> =
            sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .fetch_all(&store.pool)
                .await
                .unwrap();
        let row = columns
            .iter()
            .map(|column| format!("coalesce(CAST({column} AS TEXT), '')"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let rows: Vec<String> = sqlx::query_scalar(&format!("SELECT {row} FROM {table}"))
            .fetch_all(&store.pool)
            .await
            .unwrap();
        text.push_str(&rows.join("\n"));
    }
    text
}

#[tokio::test]
async fn authorization_code_flow_stores_only_hashes_and_rotates_refresh_tokens() {
    let (store, owner) = store().await;
    let secret = random_secret("mcs").unwrap();
    store
        .mcp_register_client(
            &Client {
                client_id: "mcp_fixture".into(),
                client_name: "Fixture assistant".into(),
                redirect_uris: vec!["https://client.example.test/callback".into()],
                auth_method: AuthMethod::ClientSecretBasic,
                secret_hash: Some(secret_hash(&secret)),
            },
            NOW,
        )
        .await
        .unwrap();
    let client = store.mcp_client("mcp_fixture").await.unwrap().unwrap();
    assert_eq!(
        client.secret_hash.as_deref(),
        Some(secret_hash(&secret).as_str())
    );

    let grant = grant(&owner, "mcp_fixture");
    store.mcp_upsert_grant(&grant).await.unwrap();
    let all = scopes(&SCOPES);
    let code = store
        .mcp_issue_code(&code_for(&grant, all.clone()), NOW)
        .await
        .unwrap();
    let record = store.mcp_take_code(&code, NOW + 1).await.unwrap().unwrap();
    assert_eq!(record.grant_id, grant.grant_id);
    assert_eq!(
        store.mcp_take_code(&code, NOW + 2).await.unwrap(),
        None,
        "single use"
    );

    let pair = store
        .mcp_issue_tokens("mcp_fixture", &grant.grant_id, RESOURCE, &all, NOW)
        .await
        .unwrap();
    assert_eq!(pair.expires_in_s, ACCESS_TTL_MS / 1000);
    let principal = store
        .mcp_principal(&pair.access_token, RESOURCE, NOW + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (principal.scopes, principal.grant),
        (all.clone(), grant.clone())
    );
    assert_eq!(
        store
            .mcp_principal(&pair.access_token, "https://other.example.test/mcp", NOW)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .mcp_principal(&pair.refresh_token, RESOURCE, NOW)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .mcp_principal(&pair.access_token, RESOURCE, NOW + ACCESS_TTL_MS)
            .await
            .unwrap(),
        None
    );

    // Another client cannot use the refresh token, and it stays usable.
    assert_eq!(
        store
            .mcp_refresh(&pair.refresh_token, "mcp_other", || NOW)
            .await
            .unwrap(),
        None
    );
    let rotated = store
        .mcp_refresh(&pair.refresh_token, "mcp_fixture", || NOW + 10)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rotated.scopes, all);
    assert!(store
        .mcp_principal(&rotated.access_token, RESOURCE, NOW + 11)
        .await
        .unwrap()
        .is_some());
    let independent = store
        .mcp_issue_tokens("mcp_fixture", &grant.grant_id, RESOURCE, &all, NOW + 11)
        .await
        .unwrap();
    assert_eq!(
        store
            .mcp_refresh(&pair.refresh_token, "mcp_fixture", || NOW + 10 + RETRY_MS)
            .await
            .unwrap(),
        None
    );
    for bearer in [&pair.access_token, &rotated.access_token] {
        assert_eq!(
            store
                .mcp_principal(bearer, RESOURCE, NOW + 13)
                .await
                .unwrap(),
            None
        );
    }
    assert_eq!(
        store
            .mcp_refresh(&rotated.refresh_token, "mcp_fixture", || NOW + 13)
            .await
            .unwrap(),
        None
    );
    for (client, active) in [("mcp_other", true), ("mcp_fixture", false)] {
        store
            .mcp_revoke_token(&independent.access_token, client)
            .await
            .unwrap();
        assert_eq!(
            store
                .mcp_principal(&independent.access_token, RESOURCE, NOW + 14)
                .await
                .unwrap()
                .is_some(),
            active
        );
    }

    let dump = stored_values(&store).await;
    for raw in [
        &secret,
        &code,
        &pair.access_token,
        &pair.refresh_token,
        &rotated.refresh_token,
    ] {
        assert!(!dump.contains(raw.as_str()), "raw secret stored");
    }
    assert!(dump.contains(&secret_hash(&rotated.refresh_token)));
}

#[tokio::test]
async fn an_ended_grant_ends_its_tokens_and_revocation_tombstones_them() {
    let (store, owner) = store().await;
    let grant = grant(&owner, "https://client.example.test/meta.json");
    assert!(grant.agent_id.starts_with("mcpdoc_") && grant.agent_id.len() == 31);
    store.mcp_upsert_grant(&grant).await.unwrap();
    let read = scopes(&["threads:read"]);
    let pair = store
        .mcp_issue_tokens(&grant.client_id, &grant.grant_id, RESOURCE, &read, NOW)
        .await
        .unwrap();
    let end = NOW + 10 * 60 * 1000;
    end_at(&store, &grant, end, end + DAY).await;
    assert_eq!(
        store
            .mcp_principal(&pair.access_token, RESOURCE, end)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .mcp_refresh(&pair.refresh_token, &grant.client_id, || end)
            .await
            .unwrap(),
        None
    );

    // Consent again opens the same grant id; then the owner revokes it.
    store.mcp_upsert_grant(&grant).await.unwrap();
    let pair = store
        .mcp_issue_tokens(&grant.client_id, &grant.grant_id, RESOURCE, &read, NOW)
        .await
        .unwrap();
    let code = store
        .mcp_issue_code(&code_for(&grant, read.clone()), NOW)
        .await
        .unwrap();
    assert_eq!(store.mcp_connections(&owner, NOW).await.unwrap().len(), 1);
    assert!(store
        .mcp_revoke_connection(&owner, &grant.grant_id, NOW)
        .await
        .unwrap());
    assert!(!store
        .mcp_revoke_connection(&owner, &grant.grant_id, NOW)
        .await
        .unwrap());
    assert_eq!(
        store
            .mcp_principal(&pair.access_token, RESOURCE, NOW)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .mcp_refresh(&pair.refresh_token, &grant.client_id, || NOW)
            .await
            .unwrap(),
        None
    );
    assert_eq!(store.mcp_take_code(&code, NOW).await.unwrap(), None);
    assert!(store.mcp_connections(&owner, NOW).await.unwrap().is_empty());
    assert!(matches!(
        store
            .mcp_issue_tokens(&grant.client_id, &grant.grant_id, RESOURCE, &read, NOW)
            .await,
        Err(StoreError::NotFound)
    ));
    // Scopes outside the three MCP scopes, duplicates or none are refused.
    for bad in [
        scopes(&["threads:admin"]),
        scopes(&["threads:read", "threads:read"]),
        vec![],
    ] {
        assert!(matches!(
            store.mcp_issue_code(&code_for(&grant, bad), NOW).await,
            Err(StoreError::Invalid)
        ));
    }
}

const DAY: i64 = 24 * 60 * 60 * 1000;

/// Give the grant and its tokens the end dates an earlier release stored.
async fn end_at(store: &Store, grant: &Grant, grant_end: i64, refresh_end: i64) {
    for (update, end) in [
        (
            "UPDATE delegated_agent_grants SET expires_at_ms = ? WHERE grant_id = ?",
            grant_end,
        ),
        (
            "UPDATE mcp_oauth_tokens SET expires_at_ms = ? WHERE grant_id = ? AND kind = 'refresh'",
            refresh_end,
        ),
    ] {
        sqlx::query(update)
            .bind(end)
            .bind(&grant.grant_id)
            .execute(&store.pool)
            .await
            .unwrap();
    }
}

async fn connected(store: &Store, owner: &str, client: &str) -> (Grant, TokenPair) {
    let grant = grant(owner, client);
    store.mcp_upsert_grant(&grant).await.unwrap();
    let read = scopes(&["threads:read"]);
    let pair = store
        .mcp_issue_tokens(client, &grant.grant_id, RESOURCE, &read, NOW)
        .await
        .unwrap();
    (grant, pair)
}

#[tokio::test]
async fn a_connection_has_no_end_date_however_rarely_it_is_used() {
    let (store, owner) = store().await;
    let (grant, pair) = connected(&store, &owner, "client_rare").await;
    let mut token = pair.refresh_token;
    for years in [1, 10, 50] {
        let at = NOW + years * 365 * DAY;
        let pair = store.mcp_refresh(&token, "client_rare", || at).await;
        let pair = pair.unwrap().expect("still connected");
        assert_eq!(pair.expires_in_s, ACCESS_TTL_MS / 1000);
        let principal = store.mcp_principal(&pair.access_token, RESOURCE, at).await;
        assert_eq!(principal.unwrap().unwrap().grant, grant);
        let later = at + ACCESS_TTL_MS;
        let principal = store.mcp_principal(&pair.access_token, RESOURCE, later);
        assert_eq!(principal.await.unwrap(), None, "access tokens stay short");
        assert_eq!(store.mcp_connections(&owner, at).await.unwrap().len(), 1);
        token = pair.refresh_token;
    }
    // The client gives its token back: the owner sees no connection any more.
    store.mcp_revoke_token(&token, "client_rare").await.unwrap();
    assert!(store.mcp_connections(&owner, NOW).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_refresh_whose_answer_was_lost_can_be_repeated_for_a_minute() {
    let (store, owner) = store().await;
    let (grant, first) = connected(&store, &owner, "client_a").await;
    let refresh = |token: &str, at: i64| {
        let (store, token) = (store.clone(), token.to_owned());
        async move { store.mcp_refresh(&token, "client_a", || at).await.unwrap() }
    };
    let lost = refresh(&first.refresh_token, NOW).await.unwrap();
    let other = store.mcp_refresh(&first.refresh_token, "client_b", || NOW + 1);
    assert_eq!(other.await.unwrap(), None, "another client");
    // Each repeat works, and none makes the time longer.
    let mut repeated = lost.clone();
    for at in [NOW + 1, NOW + RETRY_MS - 1] {
        repeated = refresh(&first.refresh_token, at).await.unwrap();
        let access = store.mcp_principal(&repeated.access_token, RESOURCE, at);
        assert!(access.await.unwrap().is_some());
    }
    let next = refresh(&repeated.refresh_token, NOW + RETRY_MS - 1).await;
    assert!(next.is_some(), "the repeated pair goes on");
    // Later reuse is theft: the whole sign-in ends.
    let late = NOW + RETRY_MS;
    assert_eq!(refresh(&first.refresh_token, late).await, None);
    for token in [&lost.refresh_token, &next.unwrap().refresh_token] {
        assert_eq!(refresh(token, late).await, None);
    }

    // After Disconnect a repeat gives nothing.
    let (_, pair) = connected(&store, &owner, "client_a").await;
    refresh(&pair.refresh_token, NOW).await.unwrap();
    let revoked = store.mcp_revoke_connection(&owner, &grant.grant_id, NOW);
    assert!(revoked.await.unwrap());
    assert_eq!(refresh(&pair.refresh_token, NOW + 1).await, None);
}

/// Two refreshes with the same token overlap: the one that waited for the
/// write lock reads its time only then, so it is a repeat and no theft.
#[tokio::test]
async fn an_overlapping_refresh_takes_its_time_under_the_write_lock() {
    let (store, owner) = store().await;
    let (_, pair) = connected(&store, &owner, "client_a").await;
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(NOW));
    let writer = store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let waiting = {
        let (store, clock, token) = (store.clone(), clock.clone(), pair.refresh_token.clone());
        tokio::spawn(async move {
            let now = || clock.load(std::sync::atomic::Ordering::SeqCst);
            store.mcp_refresh(&token, "client_a", now).await.unwrap()
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!waiting.is_finished(), "it waits for the lock");
    clock.store(NOW + 5, std::sync::atomic::Ordering::SeqCst);
    writer.rollback().await.unwrap();
    assert!(waiting.await.unwrap().is_some());
    let end: i64 = sqlx::query_scalar(
        "SELECT expires_at_ms FROM mcp_oauth_tokens WHERE status='spent' AND kind='refresh'",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(end, NOW + 5 + RETRY_MS);
}

#[tokio::test]
async fn a_start_removes_end_dates_of_live_connections_and_revives_nothing() {
    let (store, owner) = store().await;
    let start = NOW + DAY;
    let mut pairs = Vec::new();
    for (name, grant_end, refresh_end) in [
        ("live", 90 * DAY, 30 * DAY),
        ("last_moment", 1, 1),
        ("grant_ended", 0, 30 * DAY),
        ("unused_too_long", 90 * DAY, 0),
        ("disconnected", 90 * DAY, 30 * DAY),
        ("reused", 90 * DAY, 30 * DAY),
    ] {
        let (grant, mut pair) = connected(&store, &owner, name).await;
        if name == "disconnected" {
            let revoked = store.mcp_revoke_connection(&owner, &grant.grant_id, NOW);
            assert!(revoked.await.unwrap());
        }
        if name == "reused" {
            let spent = pair.refresh_token.clone();
            pair = store
                .mcp_refresh(&spent, name, || NOW)
                .await
                .unwrap()
                .unwrap();
            let reuse = store.mcp_refresh(&spent, name, || NOW + RETRY_MS).await;
            assert_eq!(reuse.unwrap(), None);
        }
        end_at(&store, &grant, start + grant_end, start + refresh_end).await;
        pairs.push((name, grant.agent_id, pair));
    }
    for _ in 0..2 {
        store.mcp_remove_end_dates(|| start).await.unwrap();
    }
    let later = start + 1000 * DAY;
    let listed = store.mcp_connections(&owner, later).await.unwrap();
    for (name, agent, pair) in &pairs {
        let live = ["live", "last_moment"].contains(name);
        assert_eq!(listed.iter().any(|c| c.agent_id == *agent), live, "{name}");
        let refreshed = store.mcp_refresh(&pair.refresh_token, name, || later).await;
        assert_eq!(refreshed.unwrap().is_some(), live, "{name}");
    }
}

#[tokio::test]
async fn a_connection_with_only_an_access_token_is_listed_until_that_ends() {
    let (store, owner) = store().await;
    let (grant, _) = connected(&store, &owner, "client_a").await;
    end_at(&store, &grant, NOW + DAY, NOW).await;
    for (at, listed) in [(NOW, 1), (NOW + ACCESS_TTL_MS, 0)] {
        let connections = store.mcp_connections(&owner, at).await.unwrap();
        assert_eq!(connections.len(), listed);
    }
}

#[tokio::test]
async fn a_start_reads_the_time_once_it_may_write() {
    let (store, owner) = store().await;
    let (grant, _) = connected(&store, &owner, "client_a").await;
    end_at(&store, &grant, NOW + 1, NOW + 1).await;
    let writer = store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let clock = std::sync::atomic::AtomicI64::new(NOW);
    let ordering = std::sync::atomic::Ordering::SeqCst;
    let (removed, ()) = tokio::join!(store.mcp_remove_end_dates(|| clock.load(ordering)), async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        clock.store(NOW + 1, ordering);
        writer.commit().await.unwrap();
    });
    removed.unwrap();
    let connections = store.mcp_connections(&owner, NOW + 1).await.unwrap();
    assert!(connections.is_empty(), "it ended during the wait");
}

#[tokio::test]
async fn consent_is_single_use_and_bound_to_owner_session() {
    let (store, owner) = store().await;
    let consent = random_secret("mcc").unwrap();
    let accounts = vec!["orkestr".to_string()];
    store
        .mcp_save_consent(
            &consent,
            &owner,
            "session-a",
            "{\"client\":\"fixture\"}",
            &accounts,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .mcp_take_consent(&consent, &owner, "session-b", NOW)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .mcp_take_consent(&consent, &owner, "session-a", NOW)
            .await
            .unwrap(),
        None
    );

    store
        .mcp_save_consent(&consent, &owner, "session-a", "{}", &accounts, NOW)
        .await
        .unwrap();
    assert_eq!(
        store
            .mcp_take_consent(&consent, &owner, "session-a", NOW + CONSENT_TTL_MS)
            .await
            .unwrap(),
        None,
        "expired"
    );
    store
        .mcp_save_consent(&consent, &owner, "session-a", "{}", &accounts, NOW)
        .await
        .unwrap();
    let record = store
        .mcp_take_consent(&consent, &owner, "session-a", NOW + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.whatsapp_read, accounts);
    assert!(!stored_values(&store).await.contains("session-a"));
}

#[tokio::test]
async fn registration_keeps_the_newest_two_hundred_clients() {
    let (store, _) = store().await;
    for index in 0..=MAX_CLIENTS {
        store
            .mcp_register_client(
                &Client {
                    client_id: format!("mcp_{index:04}"),
                    client_name: "Fixture".into(),
                    redirect_uris: vec!["https://client.example.test/cb".into()],
                    auth_method: AuthMethod::None,
                    secret_hash: None,
                },
                NOW + index,
            )
            .await
            .unwrap();
    }
    assert_eq!(store.mcp_client("mcp_0000").await.unwrap(), None);
    assert!(store.mcp_client("mcp_0001").await.unwrap().is_some());
    let public_with_secret = Client {
        client_id: "mcp_bad".into(),
        client_name: "Fixture".into(),
        redirect_uris: vec!["https://client.example.test/cb".into()],
        auth_method: AuthMethod::None,
        secret_hash: Some("a".repeat(64)),
    };
    assert!(matches!(
        store.mcp_register_client(&public_with_secret, NOW).await,
        Err(StoreError::Invalid)
    ));
}

async fn home(store: &Store) -> String {
    sqlx::query_scalar("SELECT id FROM conversations WHERE standalone = 0")
        .fetch_one(&store.pool)
        .await
        .unwrap()
}

async fn conversation(store: &Store, owner: &str, v1_thread: Option<&str>) -> String {
    linked_conversation(store, owner, v1_thread, None).await
}

async fn linked_conversation(
    store: &Store,
    owner: &str,
    v1_thread: Option<&str>,
    parent: Option<&str>,
) -> String {
    let id = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO conversations(id, owner_id, standalone) VALUES (?, ?, 1)")
        .bind(&id)
        .bind(owner)
        .execute(&store.pool)
        .await
        .unwrap();
    if let Some(thread) = v1_thread {
        sqlx::query(
            "INSERT INTO conversation_lineage
                (owner_id, conversation_id, source_instance, source_thread_id, source_parent_thread_id, recorded_at_ms)
             VALUES (?, ?, 'fixture-instance', ?, ?, 1)",
        )
        .bind(owner)
        .bind(&id)
        .bind(thread)
        .bind(parent)
        .execute(&store.pool)
        .await
        .unwrap();
    }
    id
}

async fn provision(
    store: &Store,
    owner: &str,
    conversation: &str,
    v1_thread: &str,
    archived: bool,
) {
    sqlx::query("INSERT INTO whatsapp_chat_provisions(owner_id,request_key,conversation_id,name,v1_thread_id,remote_thread_id,stage,archived,created_at_ms,updated_at_ms) VALUES(?,?,?,?,?,?,6,?,1,1)")
        .bind(owner)
        .bind(Uuid::new_v4().to_string())
        .bind(conversation)
        .bind("Fixture")
        .bind(v1_thread)
        .bind(Uuid::new_v4().to_string())
        .bind(archived)
        .execute(&store.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_chat_is_reached_by_its_v1_thread_else_by_its_own_id() {
    let (store, owner) = store().await;
    let home = home(&store).await;
    let mut chats = Vec::new();
    for (thread, lineage, archived) in [
        ("fixture-provisioned", None, false),
        ("fixture-both", Some("fixture-lineage"), false),
        ("fixture-archived", None, true),
        ("fixture-hidden", None, false),
        ("whatsapp-core:fixture-binding", None, false),
    ] {
        let id = conversation(&store, &owner, lineage).await;
        provision(&store, &owner, &id, thread, archived).await;
        chats.push(id);
    }
    sqlx::query("INSERT INTO sidebar_hidden_entries(owner_id, entry_key, hidden_at_ms) VALUES (?, 'v1:fixture-hidden', 1)")
        .bind(&owner)
        .execute(&store.pool)
        .await
        .unwrap();
    let grant = grant(&owner, "mcp_fixture");
    store.mcp_upsert_grant(&grant).await.unwrap();
    for access in [Access::Observe, Access::Reply, Access::Message] {
        let reached = store.mcp_bridge_conversations(&grant, access).await;
        let reached = reached.unwrap().into_iter();
        assert_eq!(
            reached
                .map(|c| (c.conversation_id, c.thread_id))
                .collect::<Vec<_>>(),
            [
                (home.clone(), home.clone()),
                (chats[0].clone(), "fixture-provisioned".to_owned()),
                (chats[1].clone(), "fixture-lineage".to_owned()),
                (chats[4].clone(), chats[4].clone()),
            ]
        );
    }
    let named = store.mcp_thread_id(&owner, &chats[0]).await.unwrap();
    assert_eq!(named, "fixture-provisioned");

    // By its name only while one listed chat has it; a hidden one never.
    for (chat, name) in [
        (0, "Fixture one"),
        (1, "Fixture two"),
        (2, "Fixture one"),
        (3, "Fixture hidden"),
        (4, "Fixture two"),
    ] {
        sqlx::query("UPDATE conversation_directory SET name=? WHERE conversation_id=?")
            .bind(name)
            .bind(&chats[chat])
            .execute(&store.pool)
            .await
            .unwrap();
    }
    for (name, found) in [
        (
            "Fixture one",
            NamedThread::One("fixture-provisioned".into()),
        ),
        ("Fixture two", NamedThread::Several),
        ("Fixture hidden", NamedThread::Unknown),
        ("fixture one", NamedThread::Unknown),
        ("fixture-lineage", NamedThread::Unknown),
        ("", NamedThread::Unknown),
    ] {
        let named = store.mcp_named_thread(&owner, name).await.unwrap();
        assert_eq!(named, found, "{name}");
    }

    // The group of the first two chats is now the last one's: a chat known
    // only by its setup is a leftover, one with a lineage stays.
    sqlx::raw_sql(&format!(
        "UPDATE whatsapp_chat_provisions SET chat_id = 'group@fixture' WHERE conversation_id IN ('{}', '{}');
         INSERT INTO whatsapp_transport_accounts(account_id, peer_id) VALUES ('fixture-account', 'fixture-peer');
         INSERT INTO whatsapp_ingress_bindings(binding_id, account_id, chat_id, chat_kind, owner_id, conversation_id, state, pending_limit)
         VALUES ('fixture-binding', 'fixture-account', 'group@fixture', 'group', '{owner}', '{}', 'enabled', 8)",
        chats[0], chats[1], chats[4]
    ))
    .execute(&store.pool)
    .await
    .unwrap();
    let reached = store
        .mcp_bridge_conversations(&grant, Access::Observe)
        .await;
    let reached = reached.unwrap().into_iter().map(|c| c.conversation_id);
    assert_eq!(
        reached.collect::<Vec<_>>(),
        [home, chats[1].clone(), chats[4].clone()]
    );
    for (given, thread) in [
        (&chats[1], "fixture-lineage"),
        (&chats[4], &chats[4]),
        (&"fixture-lineage".to_owned(), "fixture-lineage"),
    ] {
        assert_eq!(store.mcp_thread_id(&owner, given).await.unwrap(), thread);
    }
    // An id that also is another chat's thread id names that thread.
    let twin = conversation(&store, &owner, Some(&chats[1])).await;
    let named = store.mcp_thread_id(&owner, &chats[1]).await.unwrap();
    assert_eq!(named, chats[1]);
    let named = store.mcp_bridge_conversation(&grant, Access::Observe, &chats[1]);
    assert_eq!(named.await.unwrap().unwrap().conversation_id, twin);
    let other = Grant {
        owner_id: "fixture-other-owner".into(),
        ..grant
    };
    let reached = store
        .mcp_bridge_conversations(&other, Access::Observe)
        .await;
    assert!(reached.unwrap().is_empty());
}

#[tokio::test]
async fn all_covers_the_owners_visible_conversations() {
    let (store, owner) = store().await;
    let linked = conversation(&store, &owner, Some("fixture-thread-1")).await;
    let second = conversation(&store, &owner, Some("fixture-thread-2")).await;
    let native = conversation(&store, &owner, None).await;
    let archived = conversation(&store, &owner, Some("fixture-thread-3")).await;
    let hidden_v1 = conversation(&store, &owner, Some("fixture-thread-4")).await;
    let child = linked_conversation(
        &store,
        &owner,
        Some("fixture-child"),
        Some("fixture-thread-3"),
    )
    .await;
    let grandchild = linked_conversation(
        &store,
        &owner,
        Some("fixture-grandchild"),
        Some("fixture-child"),
    )
    .await;
    let wa_archived = conversation(&store, &owner, Some("fixture-wa")).await;
    provision(&store, &owner, &wa_archived, "fixture-wa", true).await;
    for key in [format!("v2:{archived}"), "v1:fixture-thread-4".to_string()] {
        sqlx::query("INSERT INTO sidebar_hidden_entries(owner_id, entry_key, hidden_at_ms) VALUES (?, ?, 1)")
            .bind(&owner)
            .bind(key)
            .execute(&store.pool)
            .await
            .unwrap();
    }
    let mut grant = grant(&owner, "mcp_fixture");
    store.mcp_upsert_grant(&grant).await.unwrap();
    let ids = |list: Vec<BridgeConversation>| {
        list.into_iter()
            .map(|c| c.conversation_id)
            .collect::<Vec<_>>()
    };
    let home = home(&store).await;
    let all = ids(store
        .mcp_bridge_conversations(&grant, Access::Observe)
        .await
        .unwrap());
    assert_eq!(
        all,
        vec![home, linked.clone(), second.clone(), native.clone()]
    );
    for excluded in [&archived, &hidden_v1, &child, &grandchild, &wa_archived] {
        assert!(store
            .mcp_bridge_conversation(&grant, Access::Message, excluded)
            .await
            .unwrap()
            .is_none());
    }
    let by_thread = store
        .mcp_bridge_conversation(&grant, Access::Reply, "fixture-thread-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(by_thread.conversation_id, linked);

    // A named list stays within the same set; a hidden id never widens it.
    grant.message = Permission::Threads(vec![
        "fixture-thread-2".into(),
        native.clone(),
        archived.clone(),
    ]);
    assert_eq!(
        ids(store
            .mcp_bridge_conversations(&grant, Access::Message)
            .await
            .unwrap()),
        vec![second, native]
    );
    // Another owner's grant reaches none of these conversations.
    let other = Grant {
        owner_id: "fixture-other-owner".into(),
        ..grant.clone()
    };
    assert!(store
        .mcp_bridge_conversations(&other, Access::Observe)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn the_journal_keeps_a_bounded_window_with_origin_and_deletions() {
    let (store, owner) = store().await;
    let epoch = secret_hash("synthetic-epoch");
    let namespaced = "codex:turn-9:item_42.final";
    sqlx::query(
        "INSERT INTO mcp_bridge_journal(owner_id,epoch,cursor,retention_floor) VALUES (?,?,10100,100)",
    )
    .bind(&owner)
    .bind(&epoch)
    .execute(&store.pool)
    .await
    .unwrap();
    for (cursor, message, kind) in [
        (101, "message-101", "message.created"),
        (102, namespaced, "message.deleted"),
    ] {
        sqlx::query("INSERT INTO mcp_bridge_changes(owner_id,cursor,thread_id,message_id,kind,origin_agent_id) VALUES (?,?,'fixture-thread',?,?,'delegated-fixture')")
            .bind(&owner)
            .bind(cursor)
            .bind(message)
            .bind(kind)
            .execute(&store.pool)
            .await
            .unwrap();
    }
    // The next change moves the window by one: cursor 100 and change 101 are gone.
    journal::record(
        &mut store.pool.acquire().await.unwrap(),
        &owner,
        "fixture-thread",
        "message-new",
        ChangeKind::Created,
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        store
            .mcp_bridge_journal(&owner, &format!("{epoch}:100"), 1)
            .await,
        Err(StoreError::Conflict)
    ));
    let page = store
        .mcp_bridge_journal(&owner, &format!("{epoch}:101"), 1)
        .await
        .unwrap();
    assert_eq!(page.current_cursor, format!("{epoch}:10101"));
    assert_eq!(page.cursor, format!("{epoch}:102"));
    assert!(page.has_more);
    assert_eq!(page.events[0].kind, ChangeKind::Deleted);
    assert_eq!(page.events[0].message_id, namespaced);
    assert_eq!(
        page.events[0].origin_agent_id.as_deref(),
        Some("delegated-fixture")
    );
    let page = store
        .mcp_bridge_journal(&owner, &page.cursor, 1)
        .await
        .unwrap();
    assert_eq!(page.events[0].message_id, "message-new");
}

#[tokio::test]
async fn passive_comment_keeps_v1_utf16_length_and_exactly_once_receipt() {
    let (store, owner) = store().await;
    let conversation = conversation(&store, &owner, Some("fixture-thread")).await;
    let grant = grant(&owner, "mcp_fixture");
    store.mcp_upsert_grant(&grant).await.unwrap();
    let pair = store
        .mcp_issue_tokens(
            &grant.client_id,
            &grant.grant_id,
            RESOURCE,
            &scopes(&SCOPES),
            NOW,
        )
        .await
        .unwrap();
    let comment = |text| {
        store.mcp_bridge_comment(
            &pair.access_token,
            RESOURCE,
            CommentRequest {
                thread_id: "fixture-thread",
                request_id: "retry",
                text,
                caused_by_message_id: None,
            },
            NOW + 1,
        )
    };
    let text = "é".repeat(8001);
    let first = comment(&text).await.unwrap();
    let retry = comment(&text).await.unwrap();
    assert!(!first.duplicate);
    assert!(retry.duplicate);
    assert_eq!(first.message_id, retry.message_id);
    assert!(matches!(
        comment("different").await,
        Err(CommentError::Conflict)
    ));
    let long = "💡".repeat(8001);
    assert!(matches!(comment(&long).await, Err(CommentError::Invalid)));
    let comments = store
        .mcp_bridge_comments(&owner, &conversation)
        .await
        .unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].text, text);
    let page = store.mcp_bridge_journal(&owner, "", 100).await.unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].message_id, first.message_id);
    assert_eq!(
        page.events[0].origin_agent_id.as_deref(),
        Some(grant.agent_id.as_str())
    );
    let posts: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM reasoning_inbox) + (SELECT count(*) FROM conversation_posts)",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(posts, 0);
}

#[tokio::test]
async fn principal_requires_the_grants_client_and_agent() {
    let (store, owner) = store().await;
    let grant = grant(&owner, "mcp_fixture");
    store.mcp_upsert_grant(&grant).await.unwrap();
    let read = scopes(&["threads:read"]);
    let pair = store
        .mcp_issue_tokens("mcp_fixture", &grant.grant_id, RESOURCE, &read, NOW)
        .await
        .unwrap();
    assert!(store
        .mcp_principal(&pair.access_token, RESOURCE, NOW)
        .await
        .unwrap()
        .is_some());
    // A token row of another client bound to this grant resolves to nothing.
    sqlx::query("UPDATE mcp_oauth_tokens SET client_id = 'mcp_other' WHERE kind = 'access'")
        .execute(&store.pool)
        .await
        .unwrap();
    assert_eq!(
        store
            .mcp_principal(&pair.access_token, RESOURCE, NOW)
            .await
            .unwrap(),
        None
    );
    // A grant whose agent id does not follow its client is refused.
    let mismatched = Grant {
        agent_id: "someone-else".into(),
        ..grant.clone()
    };
    assert!(matches!(
        store.mcp_upsert_grant(&mismatched).await,
        Err(StoreError::Invalid)
    ));
}

/// Reverse the unused MCP OAuth schema so an isolated fixture can rewind
/// earlier migrations.
pub(crate) async fn downgrade_empty_mcp_oauth(conn: &mut sqlx::SqliteConnection) {
    use sha2::Sha384;
    const FORWARD: &[u8] = include_bytes!("../../migrations/0144_mcp_oauth.sql");
    const PIN: &str = include_str!("../../migrations-down/0144_mcp_oauth.sha384");
    let (version, checksum): (i64, Vec<u8>) = sqlx::query_as(
        "SELECT version,checksum FROM _sqlx_migrations ORDER BY version DESC LIMIT 1",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    let expected = Sha384::digest(FORWARD);
    assert_eq!(version, 144);
    assert_eq!(checksum.as_slice(), expected.as_slice());
    assert_eq!(format!("{expected:x}\n"), PIN);
    let guards: serde_json::Value = serde_json::from_str(include_str!(
        "../../migrations-down/0144_mcp_oauth.guards.json"
    ))
    .unwrap();
    for guard in guards["must_be_empty"].as_array().unwrap() {
        let used: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM {})",
            guard.as_str().unwrap()
        ))
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert!(!used);
    }
    sqlx::raw_sql(include_str!(
        "../../migrations-down/0144_mcp_oauth.down.sql"
    ))
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=144")
        .execute(conn)
        .await
        .unwrap();
}

#[tokio::test]
async fn reviewed_down_step_restores_the_0143_schema() {
    let dir = std::env::temp_dir().join(format!("mcp-oauth-down-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("core.sqlite3");
    let store = crate::test_template::open(&path).await;
    store.close().await;
    use sqlx::Connection;
    let mut conn = sqlx::SqliteConnection::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    crate::whatsapp_egress::tests::downgrade_empty_delivery_proof(&mut conn)
        .await
        .unwrap();
    downgrade_empty_mcp_oauth(&mut conn).await;
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'mcp_oauth%' OR name LIKE 'mcp_bridge%' OR name = 'delegated_agent_grants'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(left, 0);
    let version: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(version, 143);
    conn.close().await.unwrap();
    let upgraded = Store::open(&path).await.unwrap();
    let files_column: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('delegated_agent_grants') WHERE name = 'files')",
    ).fetch_one(&upgraded.pool).await.unwrap();
    assert!(files_column);
    upgraded.close().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pkce_and_basic_credentials_follow_the_rfcs() {
    // RFC 7636 appendix B.
    assert_eq!(
        pkce_s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let header = format!("Basic {}", STANDARD.encode("mcp_fixture:a%2Bb%3Ac"));
    assert_eq!(
        basic_credentials(&header),
        Some(("mcp_fixture".into(), "a+b:c".into()))
    );
    assert_eq!(basic_credentials("Bearer x"), None);
    assert_eq!(basic_credentials("Basic !!"), None);
}

#[tokio::test]
async fn the_id_of_a_hidden_or_archived_chat_is_no_name() {
    let (store, owner) = store().await;
    let hidden = conversation(&store, &owner, None).await;
    provision(&store, &owner, &hidden, "fixture-hidden", false).await;
    let archived = conversation(&store, &owner, None).await;
    provision(&store, &owner, &archived, "fixture-archived", true).await;
    sqlx::query("INSERT INTO sidebar_hidden_entries(owner_id, entry_key, hidden_at_ms) VALUES (?, 'v1:fixture-hidden', 1)")
        .bind(&owner)
        .execute(&store.pool)
        .await
        .unwrap();
    let other = conversation(&store, &owner, None).await;
    let named = async |name: &str| {
        sqlx::query("UPDATE conversation_directory SET name=? WHERE conversation_id=?")
            .bind(name)
            .bind(&other)
            .execute(&store.pool)
            .await
            .unwrap();
        store.mcp_named_thread(&owner, name).await.unwrap()
    };
    for id in ["fixture-hidden", &hidden, "fixture-archived", &archived] {
        assert_eq!(named(id).await, NamedThread::Unknown, "{id}");
    }
    assert_eq!(named("Other").await, NamedThread::One(other.clone()));
}
