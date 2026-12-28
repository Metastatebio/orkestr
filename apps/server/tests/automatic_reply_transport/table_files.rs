//! Tables of a reply on their way to WhatsApp: text, pictures, Excel file.
use super::egress_answers::{accepted_input, answered, binding as observed, relay};
use super::egress_sources::{binding, post, send_scope};
use super::*;
use orkestr_v2_contracts::ConversationPostAuthor::Coordinator;
use orkestr_v2_server::message_attachments::ExportDir;
use orkestr_v2_server::whatsapp_egress::observer::{
    self,
    answers::{
        self,
        inputs::{drive_all, InputWatch, Origin},
    },
    replay::ReplayView,
    Action, BindingPolicy, EgressLedger, ObserverState, Pass,
};
use orkestr_v2_store_sqlite::whatsapp_egress::LocalInput;
use sha2::{Digest, Sha256};
use sqlx::Connection;
use std::io::Read;

const TABLE: &str = "## Orders\n\n| Item | Count | File |\n|---|---|---|\n\
    | Çay | 12 | /home/fixture/private/tea.pdf |\n| Süßes | 7 | - |\n\nPlease check.";
const LINE: &str = "📊 Table: picture and Excel file";
const NOW: i64 = 1_800_000_010_000;

/// Effect, part, text, file name, media type and digest of one send.
type Send = (
    String,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

async fn database(c: &Case) -> sqlx::SqliteConnection {
    sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap()
}

async fn sql(c: &Case, statement: &str) {
    let mut db = database(c).await;
    sqlx::query(statement).execute(&mut db).await.unwrap();
    db.close().await.unwrap();
}

async fn queued(c: &Case) -> Vec<Send> {
    let mut db = database(c).await;
    let rows = sqlx::query_as(
        "SELECT source_effect_id, part_index, json_extract(action_json,'$.text'),
                json_extract(action_json,'$.attachment.filename'),
                json_extract(action_json,'$.attachment.media_type'), f.sha256
         FROM whatsapp_sends s LEFT JOIN whatsapp_send_files f USING(send_id) ORDER BY s.sequence",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    rows
}

fn exports(c: &Case) -> ExportDir {
    ExportDir {
        dir: c.root.clone(),
        gid: None,
    }
}

/// One ordered group of text, picture and workbook; returns the text.
fn assert_group(rows: &[Send]) -> &str {
    let [text, picture, workbook] = rows else {
        panic!("{rows:?}");
    };
    assert!(
        rows.iter().all(|row| row.0 == text.0),
        "one output: {rows:?}"
    );
    assert_eq!([text.1, picture.1, workbook.1], [0, 1, 2]);
    assert!(
        text.2.contains(LINE) && !text.2.contains("| Çay"),
        "{}",
        text.2
    );
    assert!(picture.2.is_empty() && workbook.2.is_empty());
    assert_eq!(picture.3.as_deref(), Some("Orders.png"));
    assert_eq!(picture.4.as_deref(), Some("image/png"));
    assert_eq!(workbook.3.as_deref(), Some("Orders.xlsx"));
    &text.2
}

/// The workbook's parts as one text.
fn workbook(c: &Case, rows: &[Send]) -> String {
    let digest = rows.last().unwrap().5.as_ref().unwrap();
    let path = c.root.join(c.conversation.to_string());
    let bytes = std::fs::read(path.join(format!("{digest}.xlsx"))).unwrap();
    assert_eq!(*digest, format!("{:x}", Sha256::digest(&bytes)));
    let field = |at: usize, len: usize| {
        bytes[at..at + len]
            .iter()
            .rev()
            .fold(0usize, |value, byte| value << 8 | usize::from(*byte))
    };
    let (mut text, mut at) = (String::new(), 0);
    while bytes[at..].starts_with(b"PK\x03\x04") {
        let data = at + 30 + field(at + 26, 2);
        at = data + field(at + 18, 4);
        flate2::read::DeflateDecoder::new(&bytes[data..at])
            .read_to_string(&mut text)
            .unwrap();
    }
    text
}

/// Core restarts after the text and again after the picture: the rest of the
/// group follows, and nothing goes twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mirrored_reply_with_a_table_reaches_the_leaf_in_order() {
    let mut c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    post(&c, "codex-coordinator-1", Coordinator, TABLE).await;
    let export = exports(&c);
    {
        let mut driver = binding(&c, send_scope(&scope));
        driver.attachment_export = Some(&export);
        assert_eq!(driver.drive_posts().await.unwrap(), 1);
    }
    let rows = queued(&c).await;
    assert_eq!(
        assert_group(&rows),
        format!("fixture: ## Orders\n\n{LINE}\n\nPlease check.")
    );
    let mut db = database(&c).await;
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT send_id FROM whatsapp_sends ORDER BY sequence")
            .fetch_all(&mut db)
            .await
            .unwrap();
    db.close().await.unwrap();
    let mut peer = c.install_peer().await;
    let mut writes = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        if index > 0 {
            whatsapp(&c, &peer).disconnected().await.unwrap();
            c.store.close().await;
            let reopened = Store::open(&c.root.join("core.sqlite3")).await.unwrap();
            c.bound = c.bound.reattach_supervisor(&reopened).await.unwrap();
            c.store = reopened;
            peer = c.install_peer().await;
            let mut driver = binding(&c, send_scope(&scope));
            driver.attachment_export = Some(&export);
            assert_eq!(driver.drive_posts().await.unwrap(), 0);
            assert_eq!(queued(&c).await, rows);
        }
        let transport = whatsapp(&c, &peer);
        ready(&transport, &peer, 1).await;
        for sent in &ids[..index] {
            let again = transport.send(sent, |_| panic!("sent twice")).await;
            assert!(again.is_err(), "{again:?}");
        }
        let send = send_whatsapp(&transport, id, &mut writes).await;
        let attachment = &send["action"]["attachment"];
        if index > 0 {
            assert_eq!(attachment["media_kind"], ["", "image", "document"][index]);
            let start: &[u8] = [&b""[..], b"\x89PNG", b"PK\x03\x04"][index];
            transport
                .read_attachment(&json_bytes(&read_request(&send)), |bytes| {
                    let (_, file) = unpack_frame(bytes);
                    assert!(file.starts_with(start));
                    assert_eq!(attachment["sha256"], format!("{:x}", Sha256::digest(file)));
                    Ok(())
                })
                .await
                .unwrap()
                .unwrap();
        }
        let receipt = json!({
            "schema_version": 1, "kind": "receipt", "receipt_id": format!("receipt:{index}"),
            "scope": send["scope"], "session_epoch": send["session_epoch"],
            "send_id": id, "attempt_id": send["attempt_id"], "observed_at_ms": "20",
            "result": {"state": "accepted", "provider_message_id": format!("provider:{index}")},
        });
        transport.observe(&json_bytes(&receipt)).await.unwrap();
    }
    assert_eq!(writes.len(), 3);
    c.cleanup().await;
}

/// A crash before any of the parts is committed leaves none; the next pass queues
/// the whole group once, with the files stored before the crash.
#[tokio::test]
async fn a_crash_between_text_and_files_loses_and_repeats_nothing() {
    let mut digests = None;
    for part in 1..=3 {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        post(&c, "codex-coordinator-1", Coordinator, TABLE).await;
        let export = exports(&c);
        let mut driver = binding(&c, send_scope(&scope));
        driver.attachment_export = Some(&export);
        sql(
            &c,
            &format!(
                "CREATE TRIGGER fixture_crash BEFORE INSERT ON whatsapp_sends
                 WHEN NEW.sequence={part} BEGIN SELECT RAISE(ABORT,'fixture crash'); END"
            ),
        )
        .await;
        assert!(driver.drive_posts().await.is_err(), "part {part}");
        assert_eq!(queued(&c).await, vec![], "part {part}");
        sql(&c, "DROP TRIGGER fixture_crash").await;
        assert_eq!(driver.drive_posts().await.unwrap(), 1);
        let rows = queued(&c).await;
        assert_group(&rows);
        let mut db = database(&c).await;
        let objects: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT source_reference_id) FROM whatsapp_send_files",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        // Queued, but its delivery mark was lost with the process.
        sqlx::query("DROP TRIGGER conversation_posts_fixed")
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query("UPDATE conversation_posts SET delivered_ms=NULL")
            .execute(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();
        assert_eq!(objects, 2);
        assert_eq!(driver.drive_posts().await.unwrap(), 1);
        assert_eq!(queued(&c).await, rows, "part {part}");
        let sent: Vec<_> = rows.into_iter().map(|row| row.5).collect();
        assert_eq!(*digests.get_or_insert(sent.clone()), sent, "same bytes");
        c.cleanup().await;
    }
}

/// An answer to a person: the text the reply settings returned is what the
/// picture and the workbook show, with local paths hidden like in the text.
#[tokio::test]
async fn an_answer_gets_reply_settings_and_path_hiding_in_its_files() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let export = exports(&c);
    let mut driver = observed(&c, send_scope(&scope), BindingPolicy::new(relay(), 0), None);
    driver.policy.attachments = true;
    driver.sources.audience.scrub_paths = true;
    driver.sources.attachment_export = Some(&export);
    driver.export_root = Some(&c.root);
    let view = ReplayView::default();
    // The settings replaced a word; the raw answer holds "Raw".
    accepted_input(
        &view,
        "6a0e0c1a-0000-4000-8000-000000000001",
        &TABLE.replace("Süßes", "Raw"),
        TABLE,
    );
    // The second pass is a restarted observer.
    for _ in 0..2 {
        let report =
            observer::drive_binding(&driver, &view, &mut ObserverState::default(), NOW, NOW)
                .await
                .unwrap();
        assert!(report.errors.is_empty(), "{report:?}");
    }
    let rows = queued(&c).await;
    assert_group(&rows);
    assert!(rows[0].0.starts_with("whatsapp-egress:reply_final:"));
    let content = workbook(&c, &rows);
    assert!(content.contains("tea.pdf (not attached)"), "{content}");
    assert!(!content.contains("/home/"), "{content}");
    assert!(content.contains("Süßes") && !content.contains("Raw"));
    c.cleanup().await;
}

/// Every kind of turn the replayed adapter cases know, with a chat whose
/// texts hide local paths.
#[tokio::test]
async fn every_kind_of_answer_sends_its_table_as_files() {
    for (name, kind, answer) in [
        (
            "reply final",
            "reply_final",
            "Here is the answer about /home/orkestr/notes.md.",
        ),
        ("timer delivers", "timer_final", "Daily check done."),
        (
            "ledger continuation",
            "ledger_continuation_final",
            "Continued the task. See /srv/out.txt",
        ),
        (
            "thread ask answer",
            "thread_ask_answer",
            "The research desk says yes.",
        ),
        (
            "web answer routine=False scrub=True",
            "web_answer",
            "Deploy is fine. See /var/log/deploy.txt\n[orkestr-attachment \
             manifest=0b0b0b0b-0000-4000-8000-000000000001 \
             reference=0b0b0b0b-0000-4000-8000-000000000002 name=\"plan.pdf\"]",
        ),
    ] {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        let export = exports(&c);
        let mut driver = observed(
            &c,
            send_scope(&scope),
            BindingPolicy::new(relay(), 10),
            None,
        );
        driver.policy.attachments = true;
        driver.sources.audience.scrub_paths = true;
        driver.sources.attachment_export = Some(&export);
        driver.export_root = Some(&c.root);
        let outputs = answered(&driver, name, answer, TABLE).await;
        let found = outputs
            .iter()
            .find(|(output, _)| output.kind.id.starts_with(kind));
        let (output, files) = found.unwrap_or_else(|| panic!("{name}: {outputs:?}"));
        for _ in 0..2 {
            observer::action::enqueue_with_files(&driver, driver.export_root, output, files)
                .await
                .unwrap();
        }
        let rows = queued(&c).await;
        assert_group(&rows);
        let content = workbook(&c, &rows);
        assert!(content.contains("tea.pdf (not attached)"), "{name}");
        assert!(!content.contains("/home/"), "{name}");
        c.cleanup().await;
    }
}

/// A version without table files sent the answers as text. The first start with
/// them reads the answers again: it sends nothing and stores nothing.
#[tokio::test]
async fn answers_sent_before_get_no_files_after_a_restart() {
    for (name, answer) in [
        (
            "reply final",
            "Here is the answer about /home/orkestr/notes.md.",
        ),
        ("timer delivers", "Daily check done."),
        (
            "ledger continuation",
            "Continued the task. See /srv/out.txt",
        ),
        ("thread ask answer", "The research desk says yes."),
        ("own message and correction", "Noted the correction."),
    ] {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        let export = exports(&c);
        let mut driver = observed(
            &c,
            send_scope(&scope),
            BindingPolicy::new(relay(), 10),
            None,
        );
        driver.sources.attachment_export = Some(&export);
        driver.export_root = Some(&c.root);
        driver.policy.attachments = false;
        let outputs = answered(&driver, name, answer, TABLE).await;
        for (output, files) in &outputs {
            assert!(files.is_empty(), "{name}");
            observer::action::enqueue_with_files(&driver, driver.export_root, output, files)
                .await
                .unwrap();
        }
        let rows = queued(&c).await;
        assert!(rows.iter().any(|row| row.2.contains("| Çay | 12 |")));

        driver.policy.attachments = true;
        let again = answered(&driver, name, answer, TABLE).await;
        assert!(again.is_empty(), "{name}: {again:?}");
        let mut db = database(&c).await;
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM attachment_objects")
            .fetch_one(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();
        assert_eq!(stored, 0, "{name}");
        assert_eq!(queued(&c).await, rows);
        c.cleanup().await;
    }
}

/// The same for the group copy of an answer to a local input, and a local
/// input without a group copy never gets files.
#[tokio::test]
async fn a_local_copy_sent_before_gets_no_files_after_a_restart() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let export = exports(&c);
    let mut driver = observed(&c, send_scope(&scope), BindingPolicy::new(relay(), 0), None);
    driver.sources.attachment_export = Some(&export);
    driver.export_root = Some(&c.root);
    let view = ReplayView::default();
    let message = "6a0e0c1a-0000-4000-8000-000000000001";
    accepted_input(&view, message, TABLE, TABLE);
    // Whether the chat takes files and the input has a group copy, and the
    // outputs and stored files after the pass.
    for (attachments, group_mirror, outputs, stored) in
        [(true, false, 0, 0), (false, true, 1, 0), (true, true, 0, 0)]
    {
        driver.policy.attachments = attachments;
        let event = "e0e0e0e0-0000-4000-8000-000000000011";
        let input = LocalInput {
            message_id: message.into(),
            event_id: event.into(),
            sequence: 11,
            admitted_ms: NOW,
            text: "Question".into(),
            role: "v1_owner".into(),
            label: "Owner".into(),
            source: "codex_desktop".into(),
            group_mirror,
            connected_assistant_label: None,
        };
        let origin = Origin::Local(Box::new(input));
        let mut watches = vec![InputWatch::new(message, event, 11, NOW, origin)];
        let mut ledger = EgressLedger::default();
        ledger.refresh(&driver).await.unwrap();
        let pass = Pass {
            binding: &driver,
            view: &view,
            ledger: &ledger,
            now_ms: NOW,
            monotonic_ms: NOW,
        };
        let emits = drive_all(&pass, &mut watches).await.unwrap();
        assert!(watches.is_empty(), "the answer was found");
        let mut sent = 0;
        for emit in emits {
            if let Some(Action::Queue { output, files }) = answers::action(&pass, emit).unwrap() {
                observer::action::enqueue_with_files(&driver, driver.export_root, &output, &files)
                    .await
                    .unwrap();
                sent += 1;
            }
        }
        assert_eq!(sent, outputs, "{attachments} {group_mirror}");
        let mut db = database(&c).await;
        let objects: i64 = sqlx::query_scalar("SELECT count(*) FROM attachment_objects")
            .fetch_one(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();
        assert_eq!(objects, stored, "{attachments} {group_mirror}");
    }
    c.cleanup().await;
}

/// The picture of a post shows exactly what the hidden-path text would show.
#[tokio::test]
async fn a_post_picture_hides_local_paths() {
    let mut pictures = Vec::new();
    let hidden = TABLE.replace("/home/fixture/private/tea.pdf", "tea.pdf (not attached)");
    for text in [TABLE, &hidden] {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        post(&c, "note", Coordinator, text).await;
        let export = exports(&c);
        let mut driver = binding(&c, send_scope(&scope));
        driver.attachment_export = Some(&export);
        assert_eq!(driver.drive_posts().await.unwrap(), 1);
        let rows = queued(&c).await;
        assert!(!workbook(&c, &rows).contains("/home/"));
        pictures.push(rows[1].5.clone());
        c.cleanup().await;
    }
    assert_eq!(pictures[0], pictures[1]);
}

/// Without files, or when storing them fails, the table goes as text once.
#[tokio::test]
async fn the_table_stays_text_when_files_cannot_go() {
    // This chat takes no files.
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let export = exports(&c);
    let mut driver = observed(&c, send_scope(&scope), BindingPolicy::new(relay(), 0), None);
    driver.policy.attachments = false;
    driver.sources.attachment_export = Some(&export);
    let view = ReplayView::default();
    accepted_input(&view, "6a0e0c1a-0000-4000-8000-000000000001", TABLE, TABLE);
    observer::drive_binding(&driver, &view, &mut ObserverState::default(), NOW, NOW)
        .await
        .unwrap();
    let rows = queued(&c).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].2.contains("| Çay | 12 |") && !rows[0].2.contains(LINE));
    c.cleanup().await;

    // The store refuses the files, then their delivery copies fail.
    for broken in ["store", "export"] {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        post(&c, "note", Coordinator, TABLE).await;
        let mut export = exports(&c);
        if broken == "store" {
            sql(
                &c,
                "CREATE TRIGGER fixture_full BEFORE INSERT ON attachment_objects
                 BEGIN SELECT RAISE(ABORT,'fixture full'); END",
            )
            .await;
        } else {
            export.dir = c.root.join("core.sqlite3");
        }
        let mut driver = binding(&c, send_scope(&scope));
        driver.attachment_export = Some(&export);
        assert_eq!(driver.drive_posts().await.unwrap(), 1, "{broken}");
        assert_eq!(driver.drive_posts().await.unwrap(), 0, "{broken}");
        let rows = queued(&c).await;
        assert_eq!(rows.len(), 1, "{broken}: {rows:?}");
        assert!(
            rows[0].2.contains("| Çay | 12 | tea.pdf (not attached) |"),
            "{}",
            rows[0].2
        );
        c.cleanup().await;
    }
}

/// The document of a long reply fails after its table files were made: the
/// reply goes once without files, with the table as text.
#[tokio::test]
async fn refused_table_files_leave_the_table_as_text() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let export = exports(&c);
    let mut driver = observed(
        &c,
        send_scope(&scope),
        BindingPolicy::new(relay(), 10),
        None,
    );
    driver.policy.attachments = true;
    driver.sources.audience.scrub_paths = true;
    driver.sources.attachment_export = Some(&export);
    driver.export_root = Some(&c.root);
    driver.sources.relay.limit = 1_000;
    let text = format!("{}\n\n{TABLE}", "Some words. ".repeat(200));
    let outputs = answered(&driver, "timer delivers", "Daily check done.", &text).await;
    let (output, files) = &outputs[0];
    assert_eq!(files.len(), 2);
    assert!(output.document.is_some());
    driver.sources.attachment_export = None;
    for _ in 0..2 {
        observer::action::enqueue_with_files(&driver, driver.export_root, output, files)
            .await
            .unwrap();
    }
    let rows = queued(&c).await;
    assert!(rows.iter().all(|row| row.3.is_none()), "{rows:?}");
    let last = &rows.last().unwrap().2;
    assert!(
        last.starts_with("The table files could not be sent."),
        "{rows:?}"
    );
    assert!(last.contains("| Çay | 12 | tea.pdf (not attached) |"));
    assert_eq!(rows.iter().filter(|row| row.2 == *last).count(), 1);
    c.cleanup().await;
}

/// A long reply whose document was stored before a crash, while its table went
/// as text: the retry with table files stores its own document.
#[tokio::test]
async fn a_long_reply_never_mixes_the_table_forms() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let text = format!("{}\n\n{TABLE}", "Some words. ".repeat(200));
    post(&c, "note", Coordinator, &text).await;
    let export = exports(&c);
    let mut driver = binding(&c, send_scope(&scope));
    driver.relay.limit = 1_000;
    driver.attachment_export = Some(&export);
    let crash = "CREATE TRIGGER fixture_crash BEFORE INSERT ON whatsapp_sends
                 BEGIN SELECT RAISE(ABORT,'fixture crash'); END";
    // The first try cannot store the table files, stores its document and crashes.
    sql(
        &c,
        "CREATE TRIGGER fixture_full BEFORE INSERT ON attachment_objects WHEN hex(substr(NEW.bytes,1,4))='89504E47'
         BEGIN SELECT RAISE(ABORT,'fixture full'); END",
    )
    .await;
    sql(&c, crash).await;
    assert!(driver.drive_posts().await.is_err());
    sql(&c, "DROP TRIGGER fixture_full").await;
    sql(&c, "DROP TRIGGER fixture_crash").await;
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    let rows = queued(&c).await;
    let document = rows
        .iter()
        .find(|row| row.4.as_deref() == Some("text/markdown"))
        .unwrap();
    let path = c.root.join(c.conversation.to_string());
    let digest = document.5.as_ref().unwrap();
    let sent = std::fs::read_to_string(path.join(format!("{digest}.md"))).unwrap();
    assert!(sent.contains(LINE) && !sent.contains("| Çay"), "{sent}");
    assert_eq!(rows.last().unwrap().3.as_deref(), Some("Orders.xlsx"));
    c.cleanup().await;
}

/// A reply's own files keep their places; the tables take what is left.
#[tokio::test]
async fn marked_files_come_first_and_the_limit_holds() {
    for (own, extra) in [(1, 2), (6, 2), (7, 1), (8, 0)] {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        let mut text = TABLE.to_owned();
        for index in 0..own {
            let name = format!("own-{index}.txt");
            let file = (name.as_str(), "text/plain");
            let marker = c
                .export_file(Uuid::new_v4(), Uuid::new_v4(), file, name.as_bytes())
                .await;
            text.push_str(&format!("\n{marker}"));
        }
        post(&c, "note", Coordinator, &text).await;
        let export = exports(&c);
        let mut driver = binding(&c, send_scope(&scope));
        driver.attachment_export = Some(&export);
        assert_eq!(driver.drive_posts().await.unwrap(), 1);
        let rows = queued(&c).await;
        assert_eq!(rows.len(), 1 + own + extra, "{own}: {rows:?}");
        assert_eq!(rows[own].3, Some(format!("own-{}.txt", own - 1)));
        match extra {
            0 => assert!(rows[0].2.contains("| Çay | 12 |")),
            _ => assert_eq!(rows.last().unwrap().3.as_deref(), Some("Orders.xlsx")),
        }
        if extra == 1 {
            assert!(rows[0].2.contains("Excel file only"), "{}", rows[0].2);
        }
        c.cleanup().await;
    }
}
