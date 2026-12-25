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

fn grant(owner: &str, client_id: &str, expires_at_ms: i64) -> Grant {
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
        expires_at_ms,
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

    assert_eq!(store.mcp_single_owner().await.unwrap(), Some(owner.clone()));
    let grant = grant(&owner, "mcp_fixture", NOW + GRANT_TTL_MS);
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
            .mcp_refresh(&pair.refresh_token, "mcp_other", NOW)
            .await
            .unwrap(),
        None
    );
    let rotated = store
        .mcp_refresh(&pair.refresh_token, "mcp_fixture", NOW + 10)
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
            .mcp_refresh(&pair.refresh_token, "mcp_fixture", NOW + 12)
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
            .mcp_refresh(&rotated.refresh_token, "mcp_fixture", NOW + 13)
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
async fn tokens_never_outlive_their_grant_and_revocation_tombstones_them() {
    let (store, owner) = store().await;
    let grant = grant(
        &owner,
        "https://client.example.test/meta.json",
        NOW + 10 * 60 * 1000,
    );
    assert!(grant.agent_id.starts_with("mcpdoc_") && grant.agent_id.len() == 31);
    store.mcp_upsert_grant(&grant).await.unwrap();
    let read = scopes(&["threads:read"]);
    let pair = store
        .mcp_issue_tokens(&grant.client_id, &grant.grant_id, RESOURCE, &read, NOW)
        .await
        .unwrap();
    assert_eq!(pair.expires_in_s, 600);
    let expiries: Vec<i64> = sqlx::query_scalar("SELECT expires_at_ms FROM mcp_oauth_tokens")
        .fetch_all(&store.pool)
        .await
        .unwrap();
    assert!(expiries.iter().all(|e| *e == grant.expires_at_ms));
    assert_eq!(
        store
            .mcp_principal(&pair.access_token, RESOURCE, grant.expires_at_ms)
            .await
            .unwrap(),
        None
    );

    // Consent again renews the same grant id; then the owner revokes it.
    let renewed = Grant {
        expires_at_ms: NOW + GRANT_TTL_MS,
        ..grant.clone()
    };
    store.mcp_upsert_grant(&renewed).await.unwrap();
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
            .mcp_refresh(&pair.refresh_token, &grant.client_id, NOW)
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
            store.mcp_issue_code(&code_for(&renewed, bad), NOW).await,
            Err(StoreError::Invalid)
        ));
    }
}

const DAY: i64 = 24 * 60 * 60 * 1000;

/// Renew the fixture grant as the page that showed it would, at `now`.
async fn renew(store: &Store, grant: &Grant, now: i64) -> Renewal {
    store
        .mcp_renew_connection(
            &grant.owner_id,
            &grant.grant_id,
            grant.created_at_ms,
            || now,
        )
        .await
        .unwrap()
}

async fn token_expiry(store: &Store, token: &str) -> i64 {
    sqlx::query_scalar("SELECT expires_at_ms FROM mcp_oauth_tokens WHERE token_hash = ?")
        .bind(secret_hash(token))
        .fetch_one(&store.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn renewal_extends_a_live_grant_and_its_live_refresh_tokens() {
    let (store, owner) = store().await;
    let end = NOW + 40 * DAY;
    let grant = grant(&owner, "client_renewal", end);
    store.mcp_upsert_grant(&grant).await.unwrap();
    let read = scopes(&["threads:read"]);
    let issue =
        |now| store.mcp_issue_tokens(&grant.client_id, &grant.grant_id, RESOURCE, &read, now);
    let lapsed = issue(NOW).await.unwrap();
    // Its own lifetime ends while the grant is still live.
    let idle = issue(NOW + 9 * DAY).await.unwrap();
    let now = end - 2 * DAY;
    let spent = issue(now).await.unwrap();
    let rotated = store
        .mcp_refresh(&spent.refresh_token, &grant.client_id, now)
        .await
        .unwrap()
        .unwrap();

    for (owner, created) in [
        ("another-owner", grant.created_at_ms),
        (owner.as_str(), grant.created_at_ms - 1),
    ] {
        let refused = store.mcp_renew_connection(owner, &grant.grant_id, created, || now);
        assert_eq!(refused.await.unwrap(), Renewal::Ended);
    }
    let renewed = Renewal::Renewed {
        previous_expires_at_ms: end,
        expires_at_ms: now + GRANT_TTL_MS,
    };
    assert_eq!(renew(&store, &grant, now).await, renewed);
    let connections = store.mcp_connections(&owner, now).await.unwrap();
    assert_eq!(connections[0].expires_at_ms, now + GRANT_TTL_MS);
    for token in [&idle.refresh_token, &rotated.refresh_token] {
        assert_eq!(token_expiry(&store, token).await, now + REFRESH_TTL_MS);
    }
    for (token, unchanged) in [
        (&lapsed.refresh_token, NOW + REFRESH_TTL_MS),
        (&spent.refresh_token, end),
        (&rotated.access_token, now + ACCESS_TTL_MS),
    ] {
        assert_eq!(token_expiry(&store, token).await, unchanged);
    }
    // A later expiry is never shortened.
    renew(&store, &grant, now - DAY).await;
    let connections = store.mcp_connections(&owner, now).await.unwrap();
    assert_eq!(connections[0].expires_at_ms, now + GRANT_TTL_MS);
    assert_eq!(
        token_expiry(&store, &idle.refresh_token).await,
        now + REFRESH_TTL_MS
    );

    // Neither an expired nor a disconnected connection comes back.
    let late = now + GRANT_TTL_MS;
    assert_eq!(renew(&store, &grant, late).await, Renewal::Ended);
    assert!(store
        .mcp_revoke_connection(&owner, &grant.grant_id, now)
        .await
        .unwrap());
    assert_eq!(renew(&store, &grant, now).await, Renewal::Ended);
    assert!(store.mcp_connections(&owner, now).await.unwrap().is_empty());
}

#[tokio::test]
async fn renewal_changes_nothing_without_a_live_refresh_token() {
    let (store, owner) = store().await;
    let grant = grant(&owner, "client_idle", NOW + GRANT_TTL_MS);
    store.mcp_upsert_grant(&grant).await.unwrap();
    assert_eq!(renew(&store, &grant, NOW).await, Renewal::SignInNeeded);
    let read = scopes(&["threads:read"]);
    let pair = store
        .mcp_issue_tokens(&grant.client_id, &grant.grant_id, RESOURCE, &read, NOW)
        .await
        .unwrap();
    let lapsed = NOW + REFRESH_TTL_MS;
    assert_eq!(renew(&store, &grant, lapsed).await, Renewal::SignInNeeded);
    let connections = store.mcp_connections(&owner, lapsed).await.unwrap();
    assert_eq!(connections[0].expires_at_ms, grant.expires_at_ms);
    assert_eq!(token_expiry(&store, &pair.refresh_token).await, lapsed);
    // One millisecond earlier the token still works, so renewal does too.
    assert!(matches!(
        renew(&store, &grant, lapsed - 1).await,
        Renewal::Renewed { .. }
    ));
}

#[tokio::test]
async fn renewal_reads_the_clock_after_it_got_the_write_lock() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let (store, owner) = store().await;
    let grant = grant(&owner, "client_waiting", NOW + DAY);
    store.mcp_upsert_grant(&grant).await.unwrap();
    let read = scopes(&["threads:read"]);
    store
        .mcp_issue_tokens(&grant.client_id, &grant.grant_id, RESOURCE, &read, NOW)
        .await
        .unwrap();
    let clock = AtomicI64::new(NOW);
    let writer = store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let renewal = store.mcp_renew_connection(&owner, &grant.grant_id, grant.created_at_ms, || {
        clock.load(Ordering::SeqCst)
    });
    let expiry = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        clock.store(grant.expires_at_ms, Ordering::SeqCst);
        writer.rollback().await.unwrap();
    };
    let (outcome, ()) = tokio::join!(renewal, expiry);
    assert_eq!(outcome.unwrap(), Renewal::Ended);
}

#[tokio::test]
async fn a_renewed_v1_connection_still_refreshes_after_its_v1_end_date() {
    let (store, owner) = store().await;
    let end = "2026-12-31T20:30:47.073Z";
    let state = V1OAuthState {
        journal: None,
        clients: vec![],
        // V1 gave this token a later date than its grant.
        tokens: vec![v1_token(
            "mrt_v1",
            "refresh",
            DOC,
            "2027-01-23T08:35:38.000Z",
            &ALL,
        )],
    };
    store
        .mcp_import_v1(
            &state,
            &[v1_grant(DOC, end)],
            &owner,
            "v1-owner",
            RESOURCE,
            NOW,
        )
        .await
        .unwrap();
    let connection = store.mcp_connections(&owner, NOW).await.unwrap().remove(0);
    let end = connection.expires_at_ms;
    assert_eq!(token_expiry(&store, "mrt_v1").await, end);

    let now = NOW + 5 * DAY;
    let renewed = store
        .mcp_renew_connection(
            &owner,
            &connection.grant_id,
            connection.created_at_ms,
            || now,
        )
        .await
        .unwrap();
    assert_eq!(
        renewed,
        Renewal::Renewed {
            previous_expires_at_ms: end,
            expires_at_ms: now + GRANT_TTL_MS,
        }
    );
    // The client stays idle past the old end, then uses the token V1 gave it
    // and rotates monthly until just before the new end.
    let mut token = "mrt_v1".to_owned();
    for at in [end + DAY, end + 30 * DAY, end + 59 * DAY, now + 89 * DAY] {
        let pair = store
            .mcp_refresh(&token, DOC, at)
            .await
            .unwrap()
            .expect("the connection continues");
        let principal = store
            .mcp_principal(&pair.access_token, RESOURCE, at)
            .await
            .unwrap()
            .expect("the new access token works");
        assert_eq!(principal.grant.whatsapp_read, ["orkestr"]);
        assert_eq!(principal.grant.message, Permission::All);
        assert_eq!(principal.grant.files, FilePermission::All);
        token = pair.refresh_token;
    }
    assert_eq!(
        store
            .mcp_refresh(&token, DOC, now + GRANT_TTL_MS)
            .await
            .unwrap(),
        None,
        "the renewed grant ends too"
    );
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

fn v1_grant(client_id: &str, expires: &str) -> V1Grant {
    let agent_id = agent_id_for_client(client_id);
    V1Grant {
        id: grant_id_for_agent(&agent_id),
        enabled: true,
        owner_user_id: "v1-owner".into(),
        agent_id,
        client_id: client_id.into(),
        agent_name: "Fixture assistant".into(),
        issuer: "orkestr".into(),
        auth_method: "orkestr-oauth".into(),
        observe: Some(V1Permission::Word("all".into())),
        reply: Some(V1Permission::Word("all".into())),
        message: Some(V1Permission::Word("all".into())),
        files: V1Files::default(),
        whatsapp_read: vec!["orkestr".into()],
        created_at: "2026-10-02T10:00:00.000Z".into(),
        expires_at: expires.into(),
    }
}

fn v1_token(raw: &str, kind: &str, client: &str, expires: &str, scopes: &[&str]) -> V1Token {
    V1Token {
        client_id: client.into(),
        user_id: "v1-owner".into(),
        grant_id: grant_id_for_agent(&agent_id_for_client(client)),
        resource: RESOURCE.into(),
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
        kind: kind.into(),
        hash: secret_hash(raw),
        expires_at: expires.into(),
    }
}

const ALL: [&str; 3] = ["threads:read", "threads:comment", "threads:message"];
const DOC: &str = "https://client.example.test/meta.json";
const DISABLED: &str = "https://disabled.example.test/meta.json";

#[tokio::test]
async fn v1_import_keeps_hashes_scopes_grants_and_expiry_without_widening() {
    let (store, owner) = store().await;
    let state = V1OAuthState {
        journal: None,
        clients: vec![V1Client {
            client_id: "mcp_registered".into(),
            client_name: "Fixture assistant".into(),
            redirect_uris: vec!["https://client.example.test/callback".into()],
            auth_method: "client_secret_basic".into(),
            secret_hash: secret_hash("mcs_fixture"),
            created_at: "2026-12-12T17:56:00.000Z".into(),
        }],
        tokens: vec![
            // Grant expires 2026-12-31: the 30-day refresh token is clamped.
            v1_token(
                "mrt_short",
                "refresh",
                "mcp_registered",
                "2027-01-11T00:00:00.000Z",
                &ALL,
            ),
            v1_token(
                "mat_short",
                "access",
                "mcp_registered",
                "2026-12-19T00:30:00.000Z",
                &ALL,
            ),
            v1_token(
                "mrt_long",
                "refresh",
                DOC,
                "2027-01-15T00:00:00.000Z",
                &["threads:read"],
            ),
            v1_token(
                "mrt_expired",
                "refresh",
                DOC,
                "2026-12-18T00:00:00.000Z",
                &ALL,
            ),
            v1_token(
                "mrt_disabled",
                "refresh",
                DISABLED,
                "2027-01-15T00:00:00.000Z",
                &ALL,
            ),
        ],
    };
    let mut disabled = v1_grant(DISABLED, "2027-03-12T00:00:00.000Z");
    disabled.enabled = false;
    let mut local = v1_grant("local-agent", "2027-03-12T00:00:00.000Z");
    local.auth_method = "fixture-adapter".into();
    let mut issuer = v1_grant("other-issuer", "2027-03-12T00:00:00.000Z");
    issuer.issuer = "fixture-issuer".into();
    let mut agent = v1_grant("agent-mismatch", "2027-03-12T00:00:00.000Z");
    agent.agent_id = "someone-else".into();
    let mut foreign = v1_grant("foreign-owner", "2027-03-12T00:00:00.000Z");
    foreign.owner_user_id = "someone-else".into();
    let grants = vec![
        v1_grant("mcp_registered", "2026-12-31T00:00:00.000Z"),
        v1_grant(DOC, "2027-03-12T00:00:00.000Z"),
        disabled,
        local,
        issuer,
        agent,
        foreign,
    ];
    let report = store
        .mcp_import_v1(&state, &grants, &owner, "v1-owner", RESOURCE, NOW)
        .await
        .unwrap();
    assert_eq!(
        report,
        ImportReport {
            clients: 1,
            grants: 2,
            tokens: 3,
            skipped_grants: 5,
            skipped_tokens: 2,
            ..ImportReport::default()
        }
    );

    let short_expiry = 1_798_675_200_000; // 2026-12-31T00:00:00Z
    let principal = store
        .mcp_principal("mat_short", RESOURCE, NOW + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(principal.scopes, scopes(&ALL));
    assert_eq!(principal.grant.grant_id, "grant_mcp_registered");
    assert_eq!(principal.grant.expires_at_ms, short_expiry);
    assert_eq!(principal.grant.whatsapp_read, vec!["orkestr".to_string()]);
    let refresh_expiry: i64 =
        sqlx::query_scalar("SELECT expires_at_ms FROM mcp_oauth_tokens WHERE token_hash = ?")
            .bind(secret_hash("mrt_short"))
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(refresh_expiry, short_expiry, "bound to the grant's expiry");
    assert_eq!(
        store
            .mcp_principal("mat_short", RESOURCE, short_expiry)
            .await
            .unwrap(),
        None,
        "the 2026-12-31 grant still ends access"
    );

    // An imported refresh token rotates for its client with its exact scopes.
    let rotated = store
        .mcp_refresh("mrt_long", DOC, NOW + 5)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rotated.scopes, scopes(&["threads:read"]));
    assert!(store
        .mcp_refresh("mrt_disabled", DISABLED, NOW)
        .await
        .unwrap()
        .is_none());
    assert!(store
        .mcp_refresh("mrt_expired", DOC, NOW)
        .await
        .unwrap()
        .is_none());
    let client = store.mcp_client("mcp_registered").await.unwrap().unwrap();
    assert_eq!(client.secret_hash, Some(secret_hash("mcs_fixture")));

    // Re-running the same import changes nothing.
    let again = store
        .mcp_import_v1(&state, &grants, &owner, "v1-owner", RESOURCE, NOW + 6)
        .await
        .unwrap();
    assert_eq!((again.clients, again.grants), (0, 0));
    let dump = stored_values(&store).await;
    for raw in ["mrt_short", "mat_short", "mrt_long", "mcs_fixture"] {
        assert!(!dump.contains(raw), "raw value stored");
    }
}

#[tokio::test]
async fn v1_reimport_preserves_spent_and_revoked_token_tombstones() {
    let (store, owner) = store().await;
    let expiry = "2027-02-01T00:00:00Z";
    let grants = [v1_grant("mcp_a", expiry)];
    let scopes = ["threads:read"];
    let state = V1OAuthState {
        journal: None,
        clients: vec![],
        tokens: vec![
            v1_token("old-refresh", "refresh", "mcp_a", expiry, &scopes),
            v1_token("old-access", "access", "mcp_a", expiry, &scopes),
        ],
    };
    store
        .mcp_import_v1(&state, &grants, &owner, "v1-owner", RESOURCE, NOW)
        .await
        .unwrap();
    let pair = store
        .mcp_refresh("old-refresh", "mcp_a", NOW + 1)
        .await
        .unwrap()
        .unwrap();
    let repeated = store
        .mcp_import_v1(&state, &grants, &owner, "v1-owner", RESOURCE, NOW + 2)
        .await
        .unwrap();
    assert_eq!(repeated.tokens, 0);
    assert_eq!(
        store
            .mcp_refresh("old-refresh", "mcp_a", NOW + 3)
            .await
            .unwrap(),
        None
    );
    let repeated = store
        .mcp_import_v1(&state, &grants, &owner, "v1-owner", RESOURCE, NOW + 4)
        .await
        .unwrap();
    assert_eq!(repeated.tokens, 0);
    for token in ["old-access", &pair.access_token] {
        assert_eq!(
            store.mcp_principal(token, RESOURCE, NOW + 5).await.unwrap(),
            None
        );
    }
    assert_eq!(
        store
            .mcp_refresh(&pair.refresh_token, "mcp_a", NOW + 5)
            .await
            .unwrap(),
        None
    );
}

/// V1 answers a refresh token it already rotated with a plain refusal. After
/// a second import a late duplicate of one must not end the renewed connection.
#[tokio::test]
async fn a_late_duplicate_of_a_token_v1_rotated_keeps_the_reimported_connection() {
    let (store, owner) = store().await;
    let expiry = "2027-02-01T00:00:00Z";
    let grants = [v1_grant("mcp_a", expiry)];
    for name in ["old", "new"] {
        let state = V1OAuthState {
            tokens: ["refresh", "access"]
                .map(|kind| {
                    v1_token(
                        &format!("{name}-{kind}"),
                        kind,
                        "mcp_a",
                        expiry,
                        &["threads:read"],
                    )
                })
                .into(),
            ..Default::default()
        };
        store
            .mcp_import_v1(&state, &grants, &owner, "v1-owner", RESOURCE, NOW)
            .await
            .unwrap();
    }
    let refresh = |token| store.mcp_refresh(token, "mcp_a", NOW + 1);
    assert_eq!(refresh("old-refresh").await.unwrap(), None);
    let principal = |token| store.mcp_principal(token, RESOURCE, NOW + 1);
    assert_eq!(principal("old-access").await.unwrap(), None);
    assert!(principal("new-access").await.unwrap().is_some());
    assert!(refresh("new-refresh").await.unwrap().is_some());
}

#[tokio::test]
async fn v1_import_refuses_widened_or_mismatched_tokens_and_commits_nothing() {
    let (store, owner) = store().await;
    let grants = vec![v1_grant("mcp_a", "2026-12-31T00:00:00.000Z")];
    let live = "2026-12-19T01:00:00.000Z";
    let read = ["threads:read"];
    for (name, token) in [
        (
            "unknown scope",
            v1_token(
                "t1",
                "access",
                "mcp_a",
                live,
                &["threads:read", "threads:admin"],
            ),
        ),
        (
            "other client",
            V1Token {
                client_id: "mcp_b".into(),
                ..v1_token("t2", "access", "mcp_a", live, &read)
            },
        ),
        (
            "bad hash",
            V1Token {
                hash: "not-a-hash".into(),
                ..v1_token("t3", "access", "mcp_a", live, &read)
            },
        ),
        (
            "other resource",
            V1Token {
                resource: "https://other.example.test/mcp".into(),
                ..v1_token("t4", "access", "mcp_a", live, &read)
            },
        ),
        ("no scope", v1_token("t5", "access", "mcp_a", live, &[])),
    ] {
        let state = V1OAuthState {
            journal: None,
            clients: vec![],
            tokens: vec![token],
        };
        let result = store
            .mcp_import_v1(&state, &grants, &owner, "v1-owner", RESOURCE, NOW)
            .await;
        assert!(matches!(result, Err(StoreError::Invalid)), "{name}");
        let rows: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM delegated_agent_grants) + (SELECT count(*) FROM mcp_oauth_tokens)",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(rows, 0, "{name}: nothing committed");
    }
    assert!(matches!(
        store
            .mcp_import_v1(
                &V1OAuthState::default(),
                &grants,
                "missing-owner",
                "v1-owner",
                RESOURCE,
                NOW
            )
            .await,
        Err(StoreError::Invalid)
    ));
}

/// The conversation every owner starts with.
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
    let grant = grant(&owner, "mcp_fixture", NOW + GRANT_TTL_MS);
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
    let mut grant = grant(&owner, "mcp_fixture", NOW + GRANT_TTL_MS);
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
async fn v1_journal_handoff_keeps_tombstones_origin_and_bounded_cursors() {
    let (store, owner) = store().await;
    let epoch = secret_hash("synthetic-v1-owner-epoch");
    let namespaced = "codex:turn-9:item_42.final";
    let maximum = format!("remote:{}id:final", "aB_9-".repeat(29));
    assert_eq!(maximum.len(), 160);
    let state = V1OAuthState {
        journal: Some(V1Journal {
            epoch: epoch.clone(),
            after: 100,
            current: 10_101,
            changes: (101..=10_101)
                .map(|cursor| JournalChange {
                    cursor,
                    thread_id: "fixture-thread".into(),
                    message_id: match cursor {
                        102 => namespaced.into(),
                        103 => maximum.clone(),
                        _ => format!("message-{cursor}"),
                    },
                    kind: if cursor == 102 {
                        ChangeKind::Deleted
                    } else {
                        ChangeKind::Created
                    },
                    origin_agent_id: Some("delegated-fixture".into()),
                })
                .collect(),
        }),
        ..Default::default()
    };
    let run = || store.mcp_import_v1(&state, &[], &owner, "v1-owner", RESOURCE, NOW);
    assert_eq!(run().await.unwrap().journal_changes, 10_000);
    assert_eq!(run().await.unwrap().journal_changes, 0);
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
    assert_eq!(page.events[0].message_id, maximum);
}

#[tokio::test]
async fn passive_comment_keeps_v1_utf16_length_and_exactly_once_receipt() {
    let (store, owner) = store().await;
    let conversation = conversation(&store, &owner, Some("fixture-thread")).await;
    let grant = grant(&owner, "mcp_fixture", NOW + GRANT_TTL_MS);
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
    let grant = grant(&owner, "mcp_fixture", NOW + GRANT_TTL_MS);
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

#[tokio::test]
async fn import_v1_file_policies_are_normalized_and_invalid_input_is_atomic() {
    let (store, owner) = store().await;
    let expires = "2026-12-31T23:59:59Z";
    let mut grants = vec![
        v1_grant("absent", expires),
        v1_grant("explicit", expires),
        v1_grant("listed", expires),
        v1_grant("denied", expires),
    ];
    for (grant, raw) in
        grants
            .iter_mut()
            .skip(1)
            .zip([r#""all""#, r#"["thread-b", "thread-a", "thread-b"]"#, "[]"])
    {
        grant.files = serde_json::from_str(raw).unwrap();
    }
    let state = V1OAuthState {
        tokens: grants
            .iter()
            .map(|grant| {
                v1_token(
                    &grant.client_id,
                    "access",
                    &grant.client_id,
                    expires,
                    &["threads:read"],
                )
            })
            .collect(),
        ..Default::default()
    };
    let mut malformed = v1_grant("malformed", expires);
    for raw in ["null", "false", "{}", r#""unknown""#, r#"["thread-a", 4]"#] {
        malformed.files = serde_json::from_str(raw).unwrap();
        let mut batch = grants.clone();
        batch.push(malformed.clone());
        assert!(matches!(
            store
                .mcp_import_v1(&state, &batch, &owner, "v1-owner", RESOURCE, NOW)
                .await,
            Err(StoreError::Invalid)
        ));
        assert!(store
            .mcp_principal("absent", RESOURCE, NOW)
            .await
            .unwrap()
            .is_none());
    }
    store
        .mcp_import_v1(&state, &grants, &owner, "v1-owner", RESOURCE, NOW)
        .await
        .unwrap();
    for (token, allowed, other, normalized) in [
        ("absent", true, true, r#""all""#),
        ("explicit", true, true, r#""all""#),
        ("listed", true, false, r#"["thread-a","thread-b"]"#),
        ("denied", false, false, "[]"),
    ] {
        let principal = store
            .mcp_principal(token, RESOURCE, NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(principal.grant.files.allows("thread-a"), allowed);
        assert_eq!(principal.grant.files.allows("other"), other);
        let raw: String =
            sqlx::query_scalar("SELECT files FROM delegated_agent_grants WHERE grant_id = ?")
                .bind(principal.grant.grant_id)
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(raw, normalized);
    }
    assert!(
        sqlx::query("UPDATE delegated_agent_grants SET files = '\"unknown\"'")
            .execute(&store.pool)
            .await
            .is_err()
    );
    // A wider file policy for a grant Core used is refused for that grant only:
    // the imported copy is revoked and its tokens are withheld.
    let listed = grants[2].id.clone();
    store
        .mcp_issue_tokens(
            &grants[2].client_id,
            &listed,
            RESOURCE,
            &["threads:read".to_owned()],
            NOW,
        )
        .await
        .unwrap();
    grants[2].files = V1Files::Valid(FilePermission::All);
    let report = store
        .mcp_import_v1(&state, &grants, &owner, "v1-owner", RESOURCE, NOW)
        .await
        .unwrap();
    assert_eq!(
        (
            report.refused_grants,
            report.revoked_grants,
            report.withheld_tokens
        ),
        (1, 1, 1)
    );
    assert!(store
        .mcp_principal("listed", RESOURCE, NOW)
        .await
        .unwrap()
        .is_none());
    let revoked: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at_ms FROM delegated_agent_grants WHERE grant_id = ?")
            .bind(&listed)
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert!(revoked.is_some());
    assert!(store
        .mcp_principal("absent", RESOURCE, NOW)
        .await
        .unwrap()
        .is_some());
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
