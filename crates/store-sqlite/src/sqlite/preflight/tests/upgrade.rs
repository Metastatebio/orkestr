use super::*;

#[tokio::test]
async fn whatsapp_0145_store_open_accepts_0143_and_the_exact_0144_checkpoint() {
    let checkpoint = mcp_oauth_checkpoint();
    assert_eq!(
        checkpoint.checksum.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "c7b48d9b2492d8c6c8256567fa6349e784e47d4329cdfceb118f79e50da7d64276884646f18aa9d24928a40117ca5799"
    );
    for with_checkpoint in [false, true] {
        let dir = Directory::new();
        let mut conn = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(dir.db())
                .create_if_missing(true)
                .foreign_keys(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
        )
        .await
        .unwrap();
        conn.ensure_migrations_table().await.unwrap();
        for migration in sqlx::migrate!("./migrations")
            .iter()
            .filter(|m| m.version <= 143)
        {
            conn.apply(migration).await.unwrap();
        }
        if with_checkpoint {
            conn.apply(&checkpoint).await.unwrap();
            sqlx::query("INSERT INTO mcp_oauth_clients VALUES('fixture-client','fixture','[\"https://example.test/\"]','none',NULL,'registered',0)")
                .execute(&mut conn).await.unwrap();
        }
        let before = conn.list_applied_migrations().await.unwrap();
        conn.close().await.unwrap();
        assert!(Store::open_current(&dir.db()).await.is_err());
        let store = Store::open(&dir.db()).await.unwrap();
        let mut conn = raw(&dir.db()).await;
        let after = conn.list_applied_migrations().await.unwrap();
        assert_eq!(after.last().unwrap().version, 145);
        for (actual, previous) in after.iter().zip(&before) {
            assert_eq!(actual.version, previous.version);
            assert_eq!(actual.checksum, previous.checksum);
        }
        if with_checkpoint {
            let client: String = sqlx::query_scalar("SELECT client_id FROM mcp_oauth_clients")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(client, "fixture-client");
        }
        conn.close().await.unwrap();
        store.close().await;
        Store::open_current(&dir.db()).await.unwrap().close().await;
        assert_eq!(Store::newer_schema(&dir.db()).await, None);
        if with_checkpoint {
            let mut conn = raw(&dir.db()).await;
            sqlx::query("UPDATE _sqlx_migrations SET checksum=X'00' WHERE version=144")
                .execute(&mut conn)
                .await
                .unwrap();
            conn.close().await.unwrap();
            refused_unchanged(&dir).await;
        }
    }
}
