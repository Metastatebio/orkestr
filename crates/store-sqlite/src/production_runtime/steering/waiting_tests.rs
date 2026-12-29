//! A waiting owner message joins the running task, once.
use super::super::tests::running;
use super::*;
use crate::production_runtime::{observation_tests::input as event, tests::Case};
use orkestr_v2_contracts::{InputAuthor, Receipt};

pub(super) async fn sql(f: &Case, statement: &str, binds: &[&str]) {
    let mut query = sqlx::query(statement);
    for bind in binds {
        query = query.bind(*bind);
    }
    query.execute(&f.store.pool).await.unwrap();
}

/// What started the running turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Head {
    /// The owner's WhatsApp message.
    Owner,
    Timer,
    /// A background result or another agent's note.
    Agent,
    /// Another person in the chat.
    Member,
    /// Another conversation's request.
    Ask,
    /// The turn that goes on with such a request after a release.
    AskContinued,
    /// The owner's message in the web app.
    Web,
}

/// The owner's WhatsApp request runs in an active window.
pub(super) async fn working() -> (Case, CodexSteeringAuthority) {
    working_on(Head::Owner).await
}

pub(super) async fn working_on(head: Head) -> (Case, CodexSteeringAuthority) {
    let (mut f, a) = running().await;
    f.handle = f.handle.clone().with_steer_waiting(SteerWaiting::All);
    let run = a.provider.run.run_id.to_string();
    let author = match head {
        Head::Owner | Head::Web => Some("owner"),
        Head::Agent => Some("v1_agent"),
        Head::Member => Some("member"),
        Head::Timer | Head::Ask | Head::AskContinued => None,
    };
    if let Some(author) = author {
        sql(&f, "INSERT INTO message_authors(message_id,author) SELECT message_id,?2 FROM production_runs WHERE id=?1", &[&run, author]).await;
    }
    sql(&f, "INSERT INTO execution_windows(id,owner_id,conversation_id,generation,state,input_message_id,input_event_id,opened_at_ms,work_deadline_ms,expires_at_ms)
             SELECT 'window',owner_id,conversation_id,1,'active',message_id,event_id,0,870000,900000 FROM production_runs WHERE id=?", &[&run]).await;
    sql(&f, "INSERT INTO whatsapp_transport_accounts(account_id,peer_id,session_epoch,enabled,session_active) VALUES('account','peer','0000000000000000001',1,1)", &[]).await;
    sql(&f, "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id,state,pending_limit) VALUES('binding','account','123@g.us','group',?,?,'enabled',8)", &[&f.owner.to_string(), &f.conversation.to_string()]).await;
    sql(&f, "INSERT INTO whatsapp_ingress_aliases(binding_id,sender_id,participant_id,role,label) VALUES('binding','sender','participant','owner','Owner')", &[]).await;
    let message: String = sqlx::query_scalar("SELECT message_id FROM production_runs WHERE id=?")
        .bind(&run)
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    joins_window(&f, &message).await;
    if matches!(head, Head::Owner | Head::Member) {
        came_in(&f, "head", &message).await;
    }
    // Synthetic provenance, without the tables' own chains.
    let mut conn = f.store.pool.acquire().await.unwrap();
    sqlx::raw_sql("PRAGMA foreign_keys=OFF")
        .execute(&mut *conn)
        .await
        .unwrap();
    let provenance = match head {
        Head::Timer => Some("INSERT INTO dormant_timer_inputs(claim_id,owner_id,namespace,generation,input_digest,message_id,event_id,scope_sequence) SELECT 'claim',owner_id,'00000000-0000-4000-8000-000000000001',1,'digest',message_id,event_id,0 FROM production_runs WHERE id=?"),
        Head::Ask => Some("INSERT INTO thread_asks(id,owner_id,source_conversation_id,source_run_id,grant_generation,request_key,target_conversation_id,text_digest,depth,input_message_id,input_event_id,created_ms) SELECT '00000000-0000-4000-8000-000000000002',owner_id,'00000000-0000-4000-8000-000000000003',id,1,'ask',conversation_id,'0000000000000000000000000000000000000000000000000000000000000000',0,message_id,event_id,0 FROM production_runs WHERE id=?"),
        Head::AskContinued => Some("INSERT INTO thread_asks(id,owner_id,source_conversation_id,source_run_id,grant_generation,request_key,target_conversation_id,text_digest,depth,input_message_id,input_event_id,created_ms) SELECT '00000000-0000-4000-8000-000000000002',owner_id,'00000000-0000-4000-8000-000000000003',id,1,'ask',conversation_id,'0000000000000000000000000000000000000000000000000000000000000000',0,'00000000-0000-4000-8000-000000000004','00000000-0000-4000-8000-000000000005',0 FROM production_runs WHERE id=?"),
        Head::Owner | Head::Agent | Head::Member | Head::Web => None,
    };
    if let Some(statement) = provenance {
        sqlx::query(statement)
            .bind(&run)
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    if head == Head::AskContinued {
        sqlx::query("UPDATE messages SET request_key='timer:release-continue:00000000-0000-4000-8000-000000000004:run' WHERE id=?")
            .bind(&message)
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    sqlx::raw_sql("PRAGMA foreign_keys=ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    (f, a)
}

async fn joins_window(f: &Case, message: &str) {
    sql(f, "INSERT INTO execution_window_inputs(owner_id,conversation_id,request_key,semantic_digest,window_id,message_id,event_id,input_request_key,receipt_json)
            SELECT m.owner_id,m.conversation_id,m.id,'digest','window',m.id,i.event_id,m.request_key,'{}' FROM messages m JOIN reasoning_inbox i ON i.message_id=m.id WHERE m.id=?", &[message]).await;
}

async fn arrives(f: &Case, key: &str, text: &str, author: InputAuthor) -> Receipt {
    let receipt = f
        .store
        .admit_attributed(
            &f.owner,
            &f.conversation,
            &MessageInput {
                client_message_id: key.into(),
                text: text.into(),
            },
            None,
            None,
            None,
            Some(author),
        )
        .await
        .unwrap()
        .receipt;
    came_in(f, key, &receipt.message_id.to_string()).await;
    joins_window(f, &receipt.message_id.to_string()).await;
    receipt
}

async fn came_in(f: &Case, key: &str, message: &str) {
    sql(f, "INSERT INTO whatsapp_ingress_events(binding_id,event_id,provider_message_id,sequence,kind,sender_id,participant_id,author_role,author_label,from_me,expects_media,accepted_epoch,grant_generation,observed_at_ms,state,metadata_sha256,content_sha256,receipt_json,message_id,accepted_event_id)
            SELECT 'binding',?1,?1,printf('%019d',m.sequence),'message','sender','participant','owner','Owner',0,0,'0000000000000000001',1,printf('%019d',1),'admitted',?2,?2,'{}',m.id,i.event_id FROM messages m JOIN reasoning_inbox i ON i.message_id=m.id WHERE m.id=?3",
        &[key, &"0".repeat(64), message]).await;
}

pub(super) async fn says(f: &Case, key: &str, text: &str) -> Receipt {
    arrives(f, key, text, InputAuthor::Owner).await
}

pub(super) async fn next(f: &Case, a: &CodexSteeringAuthority) -> Option<Box<ConsumedSteering>> {
    f.handle.steer_waiting_owner_input(a).await.unwrap()
}

pub(super) fn write(f: &Case, delivery: &mut ConsumedSteering) {
    f.handle
        .with_codex_steering_fence(delivery, 0, 1, || Ok::<_, ()>(1))
        .unwrap()
        .unwrap();
}

/// Inbox state and the run that took it.
pub(super) async fn inbox(f: &Case, receipt: &Receipt) -> (String, Option<String>) {
    sqlx::query_as("SELECT state,admitted_run_id FROM reasoning_inbox WHERE event_id=?")
        .bind(receipt.event_id.to_string())
        .fetch_one(&f.store.pool)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_quick_messages_join_one_after_the_other() {
    let (f, a) = working().await;
    let run = a.provider.run.run_id.to_string();
    let first = says(&f, "first", "Use the other file.").await;
    let second = says(&f, "second", "And tell me when.").await;
    let mut delivery = next(&f, &a).await.unwrap();
    assert_eq!(delivery.text(), "Use the other file.");
    assert_eq!(
        delivery.turn_text(),
        format!("{NOTE}\n\nUse the other file.")
    );
    assert_eq!(
        inbox(&f, &first).await,
        ("consumed".into(), Some(run.clone()))
    );
    // The second waits for the answer to the first.
    assert!(next(&f, &a).await.is_none());
    write(&f, &mut delivery);
    f.handle
        .acknowledge_codex_steering(*delivery, 1, true)
        .await
        .unwrap();
    let delivery = next(&f, &a).await.unwrap();
    assert_eq!(delivery.text(), "And tell me when.");
    assert_eq!(inbox(&f, &second).await, ("consumed".into(), Some(run)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_message_gets_a_turn_of_its_own_and_is_not_offered_again() {
    for ended in [false, true] {
        let (f, a) = working().await;
        let message = says(&f, "late", "One more thing.").await;
        let mut delivery = next(&f, &a).await.unwrap();
        write(&f, &mut delivery);
        if ended {
            let end = event(
                &a.provider,
                2,
                ProviderEvent::CompletedProposal { synthetic: false },
            );
            f.handle
                .append_provider_event(&f.owner, &a.provider, &end)
                .await
                .unwrap();
        }
        f.handle
            .acknowledge_codex_steering(*delivery, 1, false)
            .await
            .unwrap();
        assert_eq!(inbox(&f, &message).await, ("queued".into(), None));
        if !ended {
            assert!(next(&f, &a).await.is_none());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unconfirmed_message_is_neither_queued_nor_written_again() {
    let (f, a) = working().await;
    let message = says(&f, "unknown", "Please check the date.").await;
    let mut delivery = next(&f, &a).await.unwrap();
    write(&f, &mut delivery);
    // Core restarts: the one-use value is gone.
    drop(delivery);
    let reopened = Store::open(&f.root.join("core.sqlite3")).await.unwrap();
    assert_eq!(inbox(&f, &message).await.0, "consumed");
    let state: String = sqlx::query_scalar("SELECT state FROM production_steering")
        .fetch_one(&reopened.pool)
        .await
        .unwrap();
    assert_eq!(state, "delivery_unknown");
    says(&f, "following", "And the time.").await;
    assert!(next(&f, &a).await.is_none());
}

/// One turn takes in what a group may hold, its first message included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_takes_in_no_more_than_a_group_may_hold() {
    async fn taken(f: &Case, a: &CodexSteeringAuthority) -> usize {
        let mut count = 0;
        while let Some(mut delivery) = next(f, a).await {
            write(f, &mut delivery);
            f.handle
                .acknowledge_codex_steering(*delivery, 1, true)
                .await
                .unwrap();
            count += 1;
        }
        count
    }
    let (f, a) = working().await;
    for n in 0..DEEP_GROUP_MAX_INPUTS + 2 {
        says(&f, &format!("short-{n}"), "One more thing.").await;
    }
    assert_eq!(taken(&f, &a).await, DEEP_GROUP_MAX_INPUTS - 1);

    let (f, a) = working().await;
    let long = "x".repeat(DEEP_GROUP_TEXT_BUDGET / 2);
    says(&f, "long-1", &long).await;
    let second = says(&f, "long-2", &long).await;
    // The first message of the turn counts too, so the second does not fit.
    assert_eq!(taken(&f, &a).await, 1);
    assert_eq!(inbox(&f, &second).await, ("queued".into(), None));
    // A shorter one does not pass it.
    says(&f, "short", "One more thing.").await;
    assert_eq!(taken(&f, &a).await, 0);
}

/// The owner's Stop holds what waits. A message on its way into the turn joins
/// them once the turn has refused it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_refused_after_a_stop_is_held() {
    let (f, a) = working().await;
    let message = says(&f, "late", "One more thing.").await;
    let mut delivery = next(&f, &a).await.unwrap();
    write(&f, &mut delivery);
    let run = a.provider.run.run_id.to_string();
    sql(&f, "INSERT INTO production_cancellations(run_id,event_id,request_key,lease_generation,dispatch_fence,lease_deadline_ms,receipt_state,inflight_status)
             SELECT id,event_id,'stop',lease_generation,dispatch_fence,lease_deadline_ms,'cancel_requested','unknown' FROM production_runs WHERE id=?", &[&run]).await;
    sql(&f, "INSERT INTO production_stop_boundaries(event_id,owner_id,conversation_id,run_id,through_scope_sequence)
             SELECT event_id,owner_id,conversation_id,id,1000 FROM production_runs WHERE id=?", &[&run]).await;
    f.handle
        .acknowledge_codex_steering(*delivery, 1, false)
        .await
        .unwrap();
    assert_eq!(inbox(&f, &message).await, ("queued".into(), None));
    let held: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ordinary_input_holds WHERE event_id=?")
            .bind(message.event_id.to_string())
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
    assert_eq!(held, 1);
}

/// Core died between taking a message and writing it, or right after: only
/// the first goes back in line when the window ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_never_written_waits_again_when_its_window_ends() {
    for written in [false, true] {
        let (f, a) = working().await;
        let run = a.provider.run.run_id.to_string();
        let message = says(&f, "taken", "Please check the date.").await;
        let mut delivery = next(&f, &a).await.unwrap();
        if written {
            write(&f, &mut delivery);
        }
        drop(delivery);
        let window = Uuid::new_v4();
        let mut tx = f.store.begin_writer().await.unwrap();
        sqlx::query("PRAGMA defer_foreign_keys=ON")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("UPDATE execution_windows SET id=?")
            .bind(window.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("UPDATE execution_window_inputs SET window_id=?")
            .bind(window.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        let back = hand_back_unwritten(&mut tx, &window).await.unwrap();
        tx.commit().await.unwrap();
        if written {
            assert!(back.is_empty());
            assert_eq!(inbox(&f, &message).await, ("consumed".into(), Some(run)));
        } else {
            assert_eq!(back, [message.event_id.to_string()]);
            assert_eq!(inbox(&f, &message).await, ("queued".into(), None));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_no_plain_message_of_the_owner_waits_as_before() {
    for (text, author) in [
        ("stop", InputAuthor::Owner),
        ("Stop!", InputAuthor::Owner),
        ("Owner: STOP", InputAuthor::Owner),
        ("/unknown now", InputAuthor::Owner),
        ("Please look at this.", InputAuthor::Member),
    ] {
        let (f, a) = working().await;
        let held = arrives(&f, "held", text, author).await;
        assert!(next(&f, &a).await.is_none(), "{text}");
        assert_eq!(inbox(&f, &held).await, ("queued".into(), None));
        // Nothing typed later passes it.
        says(&f, "later", "A later message.").await;
        assert!(next(&f, &a).await.is_none(), "{text}");
    }
    let (f, a) = working().await;
    says(&f, "photo", "See the photo.").await;
    sql(
        &f,
        "UPDATE whatsapp_ingress_events SET expects_media=1 WHERE event_id='photo'",
        &[],
    )
    .await;
    assert!(next(&f, &a).await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_task_in_a_chosen_chat_is_added_to() {
    let (mut f, a) = working().await;
    says(&f, "mine", "Use the other file.").await;
    for (chats, joins) in [
        (SteerWaiting::Off, false),
        (SteerWaiting::Only(Default::default()), false),
        (
            SteerWaiting::Only(std::sync::Arc::new([f.conversation.clone()].into())),
            true,
        ),
    ] {
        f.handle = f.handle.clone().with_steer_waiting(chats);
        assert_eq!(next(&f, &a).await.is_some(), joins);
    }
}

#[test]
fn only_a_bare_word_or_a_slash_is_a_command() {
    for text in [
        "stop",
        " Stop. ",
        "/goal x",
        "Name: stop",
        "Name: /help",
        "iptal!",
    ] {
        assert!(command(text), "{text}");
    }
    for text in ["stop the server at 5", "please stop", "Name: hello", ""] {
        assert!(!command(text), "{text}");
    }
}

/// The turn is told what the message is, and what its own task is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_joins_every_task_whose_messages_are_for_the_chat() {
    for (head, note) in [
        (Head::Owner, Some(NOTE)),
        (Head::Timer, Some(NOTE_ELSEWHERE)),
        (Head::Agent, Some(NOTE_ELSEWHERE)),
        (Head::Member, None),
        (Head::Ask, None),
        (Head::AskContinued, None),
        (Head::Web, None),
    ] {
        let (f, a) = working_on(head).await;
        let message = says(&f, "added", "What is the state?").await;
        let turn = next(&f, &a).await.map(|delivery| delivery.turn_text());
        let expected = note.map(|note| format!("{note}\n\nWhat is the state?"));
        assert_eq!(turn, expected, "{head:?}");
        let state = if note.is_some() { "consumed" } else { "queued" };
        assert_eq!(inbox(&f, &message).await.0, state, "{head:?}");
        // The message stays the owner's, and the task gets no author from it.
        let authors: Vec<Option<String>> = sqlx::query_scalar("SELECT a.author FROM messages m LEFT JOIN message_authors a ON a.message_id=m.id WHERE m.id=?1 OR m.id=(SELECT message_id FROM production_runs WHERE id=?2) ORDER BY m.sequence DESC")
            .bind(message.message_id.to_string())
            .bind(a.provider.run.run_id.to_string())
            .fetch_all(&f.store.pool)
            .await
            .unwrap();
        let own = match head {
            Head::Owner | Head::Web => Some("owner".to_owned()),
            Head::Agent => Some("v1_agent".to_owned()),
            Head::Member => Some("member".to_owned()),
            Head::Timer | Head::Ask | Head::AskContinued => None,
        };
        assert_eq!(authors, [Some("owner".to_owned()), own], "{head:?}");
    }
}

/// The stored text of a reply names what it quotes, and goes in whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_joins_with_the_words_it_quotes() {
    for head in [Head::Owner, Head::Agent] {
        let (f, a) = working_on(head).await;
        let text = "[WhatsApp: Chat]\n\n[Replying to Orkestr message: \"Use A or B?\"]\n\nTake B.";
        let reply = says(&f, "reply", text).await;
        sql(&f, "INSERT INTO message_reply_to(message_id,reply_to) VALUES(?,json_object('text','Use A or B?','is_own_reply',json('true')))", &[&reply.message_id.to_string()]).await;
        let delivery = next(&f, &a).await.unwrap();
        assert_eq!(delivery.text(), text);
        assert!(delivery.turn_text().ends_with(text), "{head:?}");
        assert_eq!(inbox(&f, &reply).await.0, "consumed");
    }
}
