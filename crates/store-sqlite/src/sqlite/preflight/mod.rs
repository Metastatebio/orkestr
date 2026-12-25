//! Inspect a consistent, expendable DB/WAL snapshot before opening an existing source.
//! The caller controls the database directory.
use super::{OpenError, OpenResult, StoreError};
use sqlx::{
    migrate::{Migrate, Migration, MigrationType, Migrator},
    sqlite::SqliteConnectOptions,
    Connection, Row, SqliteConnection,
};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[cfg(unix)]
mod snapshot;

/// Exact R-I checkpoint SQL from Product #81 at 2709558b. It is recognized
/// when already applied, while R-J can still upgrade directly from 0143.
pub(crate) fn mcp_oauth_checkpoint() -> Migration {
    Migration::new(
        144,
        "mcp oauth".into(),
        MigrationType::Simple,
        include_str!("0144_mcp_oauth.fixture.sql").into(),
        false,
    )
}

fn migrations(has_mcp_oauth_checkpoint: bool) -> Migrator {
    let mut migrator = sqlx::migrate!("./migrations");
    if has_mcp_oauth_checkpoint && !migrator.version_exists(144) {
        let migrations = migrator.migrations.to_mut();
        let index = migrations.partition_point(|migration| migration.version < 144);
        migrations.insert(index, mcp_oauth_checkpoint());
    }
    migrator
}

pub(super) async fn apply(connection: &mut SqliteConnection) -> OpenResult<()> {
    connection
        .ensure_migrations_table()
        .await
        .map_err(OpenError::db)?;
    let applied = connection
        .list_applied_migrations()
        .await
        .map_err(OpenError::db)?;
    migrations(applied.iter().any(|migration| migration.version == 144))
        .run(connection)
        .await
        .map_err(OpenError::db)
}

async fn snapshot(path: &Path) -> OpenResult<Scratch> {
    #[cfg(unix)]
    {
        let path = path.to_owned();
        let operation = crate::store_diagnostics::operation();
        tokio::task::spawn_blocking(move || match operation {
            Some(operation) => operation.sync_scope(|| snapshot::take(&path)),
            None => snapshot::take(&path),
        })
        .await
        .map_err(OpenError::db)?
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(StoreError::Unavailable.into())
    }
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Scratch {
    fn new(parent: &Path) -> OpenResult<Self> {
        let path = parent.join(format!(".intake-preflight-{}", Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path).map_err(OpenError::db)?;
        Ok(Self(path))
    }
}
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Returns true only for an atomically created new file. Existing empty files
/// are foreign; an interrupted initialization requires explicit reconciliation.
pub(super) async fn prepare(path: &Path) -> OpenResult<bool> {
    if !path.try_exists().map_err(OpenError::db)? {
        for suffix in ["-wal", "-shm", "-journal"] {
            if sidecar(path, suffix).try_exists().map_err(OpenError::db)? {
                return Err(StoreError::Invalid.into());
            }
        }
    }
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => {
            drop(file);
            return Ok(true);
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(OpenError::db(error)),
    }
    inspect(path, false).await?;
    Ok(false)
}

/// Emergency operator writes require the exact current schema. Inspect only an
/// expendable copy; neither source migration nor initialization is permitted.
pub(super) async fn current(path: &Path) -> OpenResult<()> {
    if !path.try_exists().map_err(OpenError::db)? {
        return Err(StoreError::Invalid.into());
    }
    inspect(path, true).await
}

/// After a refused open: `Some((recorded, known))` when an existing database
/// records more migrations than this binary knows, i.e. a newer Orkestr wrote
/// it. Reads an expendable copy like `inspect`; never touches the source, its
/// sidecars or any recovery state. Any doubt answers `None`.
pub(super) async fn newer_schema(path: &Path) -> Option<(usize, usize)> {
    crate::paths::validate(path).ok()?;
    if !path.try_exists().ok()? || sidecar(path, "-journal").try_exists().ok()? {
        return None;
    }
    let scratch = snapshot(path).await.ok()?;
    let copied = scratch.0.join("probe.sqlite3");
    let mut probe = SqliteConnection::connect_with(&crate::migration_options(
        SqliteConnectOptions::new()
            .filename(&copied)
            .create_if_missing(false),
    ))
    .await
    .ok()?;
    let applied = probe.list_applied_migrations().await.ok();
    let _ = probe.close().await;
    let applied = applied?;
    let known = migrations(applied.iter().any(|migration| migration.version == 144))
        .iter()
        .count();
    let recorded = applied.len();
    (recorded > known).then_some((recorded, known))
}

/// WAL stores have no rollback journal. Never recover a foreign hot journal.
pub(super) fn no_rollback_journal(path: &Path) -> OpenResult<()> {
    if sidecar(path, "-journal")
        .try_exists()
        .map_err(OpenError::db)?
    {
        return Err(StoreError::Invalid.into());
    }
    Ok(())
}

/// The connected database has exactly this version's schema.
pub(super) async fn identify_current(connection: &mut SqliteConnection) -> OpenResult<()> {
    let (migrator, count) = identify(connection).await?;
    if count != migrator.iter().count() {
        return Err(StoreError::Invalid.into());
    }
    Ok(())
}

async fn inspect(path: &Path, current_only: bool) -> OpenResult<()> {
    no_rollback_journal(path)?;
    let scratch = snapshot(path).await?;
    let copied = scratch.0.join("probe.sqlite3");
    // The rehearsal migrates like Store::open does: temporary storage in memory.
    let mut probe = SqliteConnection::connect_with(&crate::migration_options(
        SqliteConnectOptions::new()
            .filename(&copied)
            .foreign_keys(true)
            .create_if_missing(false),
    ))
    .await
    .map_err(OpenError::db)?;
    let result: OpenResult<()> = async {
        if current_only {
            identify_current(&mut probe).await?;
        } else {
            let (migrator, _) = identify(&mut probe).await?;
            // Rehearse all pending upgrades on the disposable copy, including
            // data constraints and inbound foreign keys, before writable open.
            migrator.run(&mut probe).await.map_err(OpenError::db)?;
        }
        let violations = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&mut probe)
            .await
            .map_err(OpenError::db)?;
        if !violations.is_empty() {
            return Err(StoreError::Invalid.into());
        }
        Ok(())
    }
    .await;
    let closed = probe.close().await.map_err(OpenError::db);
    result?;
    closed?;
    Ok(())
}

async fn schema(connection: &mut SqliteConnection) -> OpenResult<Vec<(String, String, String)>> {
    let rows = sqlx::query(
        "SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name",
    )
    .fetch_all(connection)
    .await
    .map_err(OpenError::db)?;
    Ok(rows
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect())
}
async fn identify(probe: &mut SqliteConnection) -> OpenResult<(Migrator, usize)> {
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&mut *probe)
        .await
        .map_err(OpenError::db)?;
    if mode != "wal" {
        return Err(StoreError::Invalid.into());
    }
    let rows = sqlx::query(
        "SELECT version,description,success,checksum FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&mut *probe)
    .await
    .map_err(OpenError::db)?;
    let migrator = migrations(rows.iter().any(|row| row.get::<i64, _>("version") == 144));
    if rows.is_empty() || rows.len() > migrator.iter().count() {
        return Err(StoreError::Invalid.into());
    }
    let mut expected = SqliteConnection::connect("sqlite::memory:")
        .await
        .map_err(OpenError::db)?;
    expected
        .ensure_migrations_table()
        .await
        .map_err(OpenError::db)?;
    for (row, migration) in rows.iter().zip(migrator.iter()) {
        if row.get::<i64, _>("version") != migration.version
            || row.get::<String, _>("description").as_str() != migration.description.as_ref()
            || !row.get::<bool, _>("success")
            || row.get::<Vec<u8>, _>("checksum").as_slice() != migration.checksum.as_ref()
        {
            return Err(StoreError::Invalid.into());
        }
        sqlx::raw_sql(&migration.sql)
            .execute(&mut expected)
            .await
            .map_err(OpenError::db)?;
    }
    // Includes tables, triggers, explicit indexes and SQLx's own metadata table.
    // A supported earlier prefix can migrate only after its schema is identified.
    let matches = schema(probe).await? == schema(&mut expected).await?;
    expected.close().await.map_err(OpenError::db)?;
    if matches {
        Ok((migrator, rows.len()))
    } else {
        Err(StoreError::Invalid.into())
    }
}

#[cfg(test)]
mod tests;
