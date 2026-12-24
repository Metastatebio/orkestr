//! A message a release cut held in the window it closed never runs. The chat
//! is asked to send it again, in the transaction that retires the message.
use super::*;
use crate::whatsapp::egress::identity;
use std::os::unix::fs::PermissionsExt;

const CLOSED: &str = "adapter_closed_release_hold";
const RESEND: &str = "Please send it again.";

struct Cut {
    h: Harness,
    records: tempdir::Dir,
}

mod tempdir {
    pub struct Dir(pub std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

impl Cut {
    /// The owner's message sat in the window of a run the release cut stopped
    /// more than the recovery's wait ago; that window is closed.
    async fn new() -> Self {
        let h = Harness::new().await;
        h.start().await.shutdown().await;
        let event = h.receive("cut-event-1").await;
        let root = std::env::temp_dir().join(format!("cut-notice-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(h.pki.path("core.sqlite3"))
                .foreign_keys(false)
                .pragma("ignore_check_constraints", "ON"),
        )
        .await
        .unwrap();
        let (owner, conversation, message, sequence): (String, String, String, i64) =
            sqlx::query_as(
                "SELECT m.owner_id,m.conversation_id,m.id,i.sequence FROM reasoning_inbox i
                 JOIN messages m ON m.id=i.message_id WHERE i.event_id=?",
            )
            .bind(&event)
            .fetch_one(&mut db)
            .await
            .unwrap();
        let (window, run) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
        // The message's own event stands in for the cut's: both 8 minutes old.
        sqlx::query("UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-8 minutes') WHERE id=?")
            .bind(&event).execute(&mut db).await.unwrap();
        sqlx::query(
            "INSERT INTO execution_windows(id,owner_id,conversation_id,generation,state,
               input_message_id,input_event_id,opened_at_ms,work_deadline_ms,expires_at_ms)
             VALUES(?1,?2,?3,1,'closed',?4,?4,unixepoch()*1000-900000,unixepoch()*1000-500000,
               unixepoch()*1000-470000)",
        )
        .bind(&window)
        .bind(&owner)
        .bind(&conversation)
        .bind(Uuid::new_v4().to_string())
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO execution_window_inputs(owner_id,conversation_id,request_key,semantic_digest,
               window_id,message_id,event_id,input_request_key,receipt_json)
             SELECT owner_id,conversation_id,request_key,semantic_digest,?,message_id,event_id,
               input_request_key,'{}' FROM execution_window_queue WHERE event_id=?",
        )
        .bind(&window)
        .bind(&event)
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE execution_window_queue SET state='dispatched',window_id=? WHERE event_id=?",
        )
        .bind(&window)
        .bind(&event)
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO production_stop_boundaries VALUES(?,?,?,?,?)")
            .bind(&event)
            .bind(&owner)
            .bind(&conversation)
            .bind(&run)
            .bind(sequence)
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO production_held_inputs VALUES(?,?,?,?,?,'stop_boundary')")
            .bind(&event)
            .bind(&conversation)
            .bind(sequence)
            .bind(&message)
            .bind(&event)
            .execute(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();
        let record = root.join(format!("{run}.json"));
        let now = crate::deploy_drain::now_ms();
        std::fs::write(
            &record,
            json!({
                "format": "orkestr-release-interruption-v1", "conversation_id": conversation,
                "run_id": run, "release_source": "c".repeat(40),
                "interrupted_at_ms": now - 480_000, "provider_generation": 0,
                "expires_at_ms": now + 600_000,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o440)).unwrap();
        Self {
            h,
            records: tempdir::Dir(root),
        }
    }

    async fn start(&self) -> WhatsAppRoute {
        let mut app = crate::AppState::new(
            self.h.store.clone(),
            "synthetic-bootstrap-token-at-least-32-bytes".into(),
            "http://localhost".into(),
        )
        .unwrap();
        app.release_interruptions = Some(Arc::new(
            crate::release_interruption::ReleaseInterruptions::bind_for_tests(&self.records.0),
        ));
        let route = self.h.start_with_app(app).await;
        wait_authority(&route).await;
        route
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement)
            .execute(&mut self.h.db().await)
            .await
            .unwrap();
    }

    async fn notices(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM whatsapp_sends WHERE source_effect_id GLOB 'whatsapp-egress:refusal_notice:*'",
        )
        .fetch_one(&mut self.h.db().await)
        .await
        .unwrap()
    }

    async fn retirement(&self) -> Option<String> {
        sqlx::query_scalar("SELECT reason FROM owner_input_retirements")
            .fetch_optional(&mut self.h.db().await)
            .await
            .unwrap()
    }

    async fn messages(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&mut self.h.db().await)
            .await
            .unwrap()
    }

    /// Several passes of the observer.
    async fn passes(&self) {
        tokio::time::sleep(Duration::from_secs(4)).await;
    }

    async fn closed(&self) {
        let (_, text) = wait_send_text(&self.h, RESEND).await;
        assert!(text.contains("Orkestr was updated"), "{text}");
        assert_eq!(self.retirement().await.as_deref(), Some(CLOSED));
        assert_eq!(self.notices().await, 1);
    }
}

/// The retirement carries the reason earlier releases already know as
/// settled, and the notice is a stored send: any release delivers it.
#[tokio::test]
async fn a_message_cut_in_its_window_is_retired_with_one_notice_and_never_admitted_again() {
    let cut = Cut::new().await;
    let messages = cut.messages().await;
    let route = cut.start().await;
    cut.closed().await;
    route.shutdown().await;
    let route = cut.start().await;
    cut.passes().await;
    route.shutdown().await;
    assert_eq!(cut.notices().await, 1, "a restart repeats nothing");
    assert_eq!(cut.messages().await, messages, "nothing is admitted again");
}

#[tokio::test]
async fn a_failure_before_the_notice_is_stored_keeps_the_message_until_the_restart() {
    let cut = Cut::new().await;
    cut.sql(
        "CREATE TRIGGER no_sends BEFORE INSERT ON whatsapp_sends
         BEGIN SELECT RAISE(ABORT,'synthetic failure'); END",
    )
    .await;
    let route = cut.start().await;
    cut.passes().await;
    route.shutdown().await;
    assert_eq!(
        cut.retirement().await,
        None,
        "no retirement without its notice"
    );
    cut.sql("DROP TRIGGER no_sends").await;
    let route = cut.start().await;
    cut.closed().await;
    route.shutdown().await;
}

/// A delayed cut pass puts the message back in line after the recovery's
/// last look: it runs, so nobody is asked to send it again.
#[tokio::test]
async fn a_message_released_at_the_last_moment_gets_no_notice() {
    let cut = Cut::new().await;
    // The notice's identity is registered just before the closing transaction.
    let message: String = sqlx::query_scalar("SELECT message_id FROM production_held_inputs")
        .fetch_one(&mut cut.h.db().await)
        .await
        .unwrap();
    let notice = identity::uuid5(identity::NOTICE, &message).to_string();
    let trigger = format!(
        "CREATE TRIGGER released AFTER INSERT ON automatic_reply_inputs
         WHEN NEW.source_identity='{notice}'
         BEGIN DELETE FROM production_held_inputs;
          UPDATE execution_window_queue SET state='queued',window_id=NULL; END"
    );
    sqlx::query(&trigger)
        .execute(&mut cut.h.db().await)
        .await
        .unwrap();
    let route = cut.start().await;
    cut.passes().await;
    route.shutdown().await;
    let registered: i64 =
        sqlx::query_scalar("SELECT count(*) FROM automatic_reply_inputs WHERE source_identity=?")
            .bind(&notice)
            .fetch_one(&mut cut.h.db().await)
            .await
            .unwrap();
    assert_eq!(registered, 1, "the recovery had decided to close it");
    assert_eq!((cut.notices().await, cut.retirement().await), (0, None));
}
