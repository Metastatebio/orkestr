//! Read a sealed delivery evidence file for one watcher invocation.
mod immutable_vfs;
mod snapshot;

use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{
    sqlite::SqliteConnectOptions, ConnectOptions, Connection, Executor, Row, SqliteConnection,
    TypeInfo, ValueRef,
};
use std::{
    future::poll_fn,
    io::{self, BufRead, BufWriter, Read, Write},
    path::Path,
    sync::Arc,
};

const MAX_REQUEST_BYTES: u64 = 4096;
const MAX_REQUESTS: usize = 250_000;
const MAX_ROW_BYTES: usize = 8 * 1024 * 1024;
const MAX_ROWS: usize = 100_000;
const MAX_QUERY_BYTES: usize = 256 * 1024 * 1024;
const MAX_SESSION_BYTES: usize = 512 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(
    tag = "query",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Query {
    Bindings,
    Messages(String, String),
    Inputs,
    BundleInputs(String),
    Exports,
    BundleExports(String),
    Routes(String),
    Chunks(String),
    RelayReceipt(String),
    TimerProofs(String, i64),
    TimerReceipt(String),
    Quote(String),
}

impl Query {
    fn statement(
        &self,
        name: &str,
    ) -> Option<sqlx::query::Query<'_, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'_>>> {
        let query = match (self, name) {
            (Self::Bindings, "adapter-evidence.sqlite3") => sqlx::query(
                "SELECT binding_id, modified_at, data, available FROM bindings ORDER BY binding_id"),
            (Self::Messages(thread, cutoff), "v1.sqlite3") => sqlx::query(
                "SELECT role, source, data FROM orkestr_thread_messages WHERE thread_id=? AND created_at>=? ORDER BY position")
                .bind(thread).bind(cutoff),
            (Self::Inputs, "ledger") => sqlx::query("SELECT public_id, data FROM inputs"),
            (Self::BundleInputs(binding), "adapter-evidence.sqlite3") => sqlx::query(
                "SELECT public_id, data FROM inputs WHERE binding_id=?").bind(binding),
            (Self::Exports, "ledger") => sqlx::query(
                "SELECT export_id, input_id, message, outcome, ack, kind, source_key FROM exports WHERE kind IN ('final','progress')"),
            (Self::BundleExports(binding), "adapter-evidence.sqlite3") => sqlx::query(
                "SELECT export_id, input_id, message, outcome, ack, kind, source_key FROM exports WHERE binding_id=? AND kind IN ('final','progress')")
                .bind(binding),
            (Self::Routes(thread), "relay.sqlite3") => sqlx::query(
                "SELECT id, message_id FROM routed WHERE thread_id=?").bind(thread),
            (Self::Chunks(payload), "relay.sqlite3") => sqlx::query(
                "SELECT json_array_length(chunks) FROM reply_payloads WHERE id=?").bind(payload),
            (Self::RelayReceipt(request), "relay.sqlite3") => sqlx::query(
                "SELECT p.provider_ids FROM reply_receipts p JOIN replies r ON r.id=p.id WHERE p.id=? AND r.state='sent'")
                .bind(request),
            (Self::TimerProofs(pattern, offset), "timer-proofs.sqlite3") => sqlx::query(
                "SELECT id, thread_id, chat_id, parent_id, answer_id, state FROM timer_notification_proofs WHERE id LIKE ? ORDER BY CAST(substr(id,?) AS INTEGER)")
                .bind(pattern).bind(offset),
            (Self::TimerReceipt(request), "timer-proofs.sqlite3") => sqlx::query(
                "SELECT provider_ids FROM timer_notification_receipts WHERE id=?").bind(request),
            (Self::Quote(id), "transport.sqlite3") => sqlx::query(
                "SELECT from_me, resolved FROM group_input_quote WHERE id=?").bind(id),
            _ => return None,
        };
        Some(query)
    }
}

async fn open(snapshot: Arc<snapshot::Snapshot>) -> io::Result<SqliteConnection> {
    let registration = immutable_vfs::Registration::prepare(snapshot)?;
    let mut connection = SqliteConnectOptions::new()
        .filename(immutable_vfs::FILE)
        .vfs(immutable_vfs::NAME)
        .read_only(true)
        .immutable(true)
        .row_buffer_size(1)
        .pragma("query_only", "ON")
        .pragma("trusted_schema", "OFF")
        .pragma("temp_store", "MEMORY")
        .disable_statement_logging()
        .connect()
        .await
        .map_err(io::Error::other)?;
    drop(registration);
    {
        let mut handle = connection.lock_handle().await.map_err(io::Error::other)?;
        // SAFETY: SQLx parks the connection's worker for this exclusive handle.
        unsafe {
            libsqlite3_sys::sqlite3_limit(
                handle.as_raw_handle().as_ptr(),
                libsqlite3_sys::SQLITE_LIMIT_LENGTH,
                2 * 1024 * 1024,
            );
        }
    }
    connection
        .execute("BEGIN")
        .await
        .map_err(io::Error::other)?;
    Ok(connection)
}

fn row_values(row: sqlx::sqlite::SqliteRow) -> sqlx::Result<Vec<Value>> {
    (0..row.len())
        .map(|column| {
            let value = row.try_get_raw(column)?;
            if value.is_null() {
                return Ok(Value::Null);
            }
            Ok(match value.type_info().name() {
                "INTEGER" => json!(row.try_get::<i64, _>(column)?),
                "REAL" => json!(row.try_get::<f64, _>(column)?),
                "BLOB" => json!({"blob": row.try_get::<Vec<u8>, _>(column)?}),
                _ => json!(row.try_get::<String, _>(column)?),
            })
        })
        .collect()
}

async fn write_rows(
    query: Query,
    name: &str,
    connection: &mut SqliteConnection,
    snapshot: &snapshot::Snapshot,
    output: &mut impl Write,
    session_bytes: &mut usize,
) -> io::Result<()> {
    let mut response_bytes = 0;
    let mut row_count = 0;
    let mut encoded = BoundedRow(Vec::new());
    let result = async {
        let statement = query
            .statement(name)
            .ok_or(sqlx::Error::InvalidArgument("delivery query scope".into()))?;
        let mut rows = statement.fetch(connection);
        while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
            row_count += 1;
            if row_count > MAX_ROWS {
                return Err(bound().into());
            }
            encoded.0.clear();
            serde_json::to_writer(&mut encoded, &row_values(row?)?).map_err(io::Error::other)?;
            let size = encoded.0.len() + 1;
            response_bytes += size;
            *session_bytes += size;
            if response_bytes > MAX_QUERY_BYTES || *session_bytes > MAX_SESSION_BYTES {
                return Err(bound().into());
            }
            output.write_all(&encoded.0)?;
            output.write_all(b"\n")?;
        }
        Ok::<(), sqlx::Error>(())
    }
    .await;
    snapshot.unchanged()?;
    let response = match result {
        Ok(()) => Value::Null,
        Err(sqlx::Error::Io(error)) => return Err(error),
        Err(error) => {
            let code = error.as_database_error().and_then(|error| error.code());
            let kind = match code
                .as_deref()
                .and_then(|code| code.parse::<i32>().ok())
                .map(|code| code & 0xff)
            {
                Some(11 | 26) => "DatabaseError",
                _ => "OperationalError",
            };
            json!({"error": kind})
        }
    };
    write_response(output, &response)?;
    output.flush()
}

fn write_response(output: &mut impl Write, response: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *output, response)?;
    writeln!(output)
}

fn bound() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "delivery evidence bound")
}

struct BoundedRow(Vec<u8>);

impl Write for BoundedRow {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.0.len() + data.len() >= MAX_ROW_BYTES {
            return Err(bound());
        }
        self.0.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serve bounded queries over one immutable view of an exact runner mount.
pub async fn serve(path: &Path) -> io::Result<()> {
    let name = snapshot::query_scope(path)?;
    let snapshot = Arc::new(snapshot::Snapshot::open(path)?);
    let opened = open(snapshot.clone()).await;
    let mut output = BufWriter::new(io::stdout().lock());
    let mut connection = match opened {
        Ok(connection) => connection,
        Err(error) => {
            writeln!(output, "{{\"open_error\":true}}")?;
            output.flush()?;
            return Err(error);
        }
    };
    writeln!(output, "{{\"ready\":true}}")?;
    output.flush()?;
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    let mut session_bytes = 0;
    for request in 0..=MAX_REQUESTS {
        line.clear();
        let len = (&mut input)
            .take(MAX_REQUEST_BYTES + 1)
            .read_until(b'\n', &mut line)?;
        if len == 0 {
            break;
        }
        if len as u64 > MAX_REQUEST_BYTES || !line.ends_with(b"\n") || request == MAX_REQUESTS {
            return Err(bound());
        }
        let query = serde_json::from_slice(&line)?;
        write_rows(
            query,
            name,
            &mut connection,
            &snapshot,
            &mut output,
            &mut session_bytes,
        )
        .await?;
    }
    connection.close().await.map_err(io::Error::other)
}
