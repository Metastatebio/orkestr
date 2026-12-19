//! Read a sealed delivery evidence file for one watcher invocation.
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{
    sqlite::SqliteConnectOptions, ConnectOptions, Connection, Executor, Row, SqliteConnection,
    TypeInfo, ValueRef,
};
use std::{
    fs::File,
    future::poll_fn,
    io::{self, BufRead, BufWriter, Read, Write},
    path::Path,
    time::Duration,
};

#[derive(Deserialize)]
#[serde(tag = "query", content = "args", rename_all = "snake_case")]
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

async fn open(path: &Path) -> io::Result<SqliteConnection> {
    let mut header = Vec::new();
    File::open(path)?.take(20).read_to_end(&mut header)?;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let immutable = header.get(18..20) == Some(&[2, 2]) && !Path::new(&wal).try_exists()?;
    let mut connection = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .immutable(immutable)
        .busy_timeout(Duration::from_secs(1))
        .pragma("query_only", "ON")
        .disable_statement_logging()
        .connect()
        .await
        .map_err(io::Error::other)?;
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
    output: &mut impl Write,
) -> io::Result<()> {
    let result = async {
        let statement = query
            .statement(name)
            .ok_or(sqlx::Error::InvalidArgument("delivery query scope".into()))?;
        let mut rows = statement.fetch(connection);
        while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
            write_response(output, &json!(row_values(row?)?))?;
        }
        Ok::<(), sqlx::Error>(())
    }
    .await;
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

/// The runner passes an exact mounted file. Only the closed queries for that file are served.
/// Each reader holds one read transaction until its input closes.
pub async fn serve(path: &Path) -> io::Result<()> {
    let name = path
        .file_name()
        .and_then(|part| part.to_str())
        .unwrap_or_default();
    let name = match name {
        "adapter-evidence.sqlite3"
        | "v1.sqlite3"
        | "relay.sqlite3"
        | "timer-proofs.sqlite3"
        | "transport.sqlite3" => name,
        other
            if other.ends_with(".sqlite3")
                && path
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|part| part == "ledgers") =>
        {
            "ledger"
        }
        _ => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
    };
    let opened = open(path).await;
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
    for line in io::stdin().lock().lines() {
        let line = line?;
        let Ok(query) = serde_json::from_str(&line) else {
            break;
        };
        write_rows(query, name, &mut connection, &mut output).await?;
    }
    connection.close().await.map_err(io::Error::other)
}
