use super::*;
use crate::ledger::tests_fixture::{ask, env, Lab};
use crate::production_runtime::ledger_fixture::LedgerCase;
use orkestr_v2_contracts::{InputAuthor, SidebarKey};

async fn update(
    case: &LedgerCase,
    conversation: &ConversationId,
    enrolled: Option<bool>,
    footer_mode: Option<FooterMode>,
) -> EnrollmentPolicy {
    case.store()
        .update_task_center_enrollment_policy(
            case.browser(),
            case.owner(),
            &EnrollmentPolicyUpdate {
                conversation: conversation.clone(),
                enrolled,
                footer_mode,
            },
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn opt_out_suppresses_dispatch_agent_writes_and_footer_without_rewriting_pilot_enrollment() {
    let lab = Lab::new().await;
    let (store, owner, browser) = (lab.store(), lab.case.owner(), lab.case.browser());
    lab.open("open", ask("question", None)).await;
    let footer = || store.ledger_whatsapp_footer(lab.case.adapter(), owner, &lab.c, "Finished.");
    assert!(footer().await.unwrap().is_some());
    update(&lab.case, &lab.c, None, Some(FooterMode::Off)).await;
    assert!(footer().await.unwrap().is_none());
    update(&lab.case, &lab.c, Some(false), Some(FooterMode::Compact)).await;
    assert!(footer().await.unwrap().is_none());
    assert!(store
        .ledger_enrollment(browser, owner, &lab.c)
        .await
        .unwrap());
    assert!(
        !store
            .ledger_agent_snapshot(&lab.grant, &lab.c)
            .await
            .unwrap()
            .enrolled
    );
    let command = env(
        "blocked",
        LedgerCommand::RequestOpen(ask("new-question", None)),
    );
    assert!(matches!(
        store
            .ledger_agent_command(&lab.grant, &lab.c, &command)
            .await,
        Err(ResourceError::Conflict("ledger_not_enrolled"))
    ));
    lab.case.finish_turn(&lab.c, "first").await;
    lab.message("second", "Another turn", Some(InputAuthor::Owner))
        .await;
    assert!(!lab.case.start_turn_enrolled(&lab.c, "second").await);
    update(&lab.case, &lab.c, Some(true), None).await;
    assert!(footer().await.unwrap().is_some());
    lab.finish().await;
}

#[tokio::test]
async fn clearing_opt_out_does_not_bind_messages_received_while_opted_out() {
    use crate::ledger::tests_binding::{link, pass, quoting};

    let lab = Lab::new().await;
    let request = lab.open("question", ask("question", None)).await;
    update(&lab.case, &lab.c, Some(false), None).await;
    let message = quoting(
        &lab,
        "during-opt-out",
        &format!("{} answer", request.short_ref),
        "",
        true,
    )
    .await;
    assert_eq!(pass(lab.store()).await, 0);
    update(&lab.case, &lab.c, Some(true), None).await;
    pass(lab.store()).await;
    assert!(link(lab.store(), message).await.is_none());
    lab.finish().await;
}

#[tokio::test]
async fn every_active_chat_is_taken_in_by_itself_and_only_an_opt_out_keeps_one_out() {
    let case = LedgerCase::new().await;
    let (store, owner) = (case.store(), case.owner());
    let new = case.conversation("New").await;
    let old = case.conversation("Old").await;
    let hidden = case.conversation("Hidden").await;
    let restricted = case.conversation("Restricted").await;
    let opted_out = case.conversation("Opted-out").await;
    for chat in [&new, &old] {
        case.message(chat, "first", "Hello", Some(InputAuthor::Owner), true)
            .await;
    }
    sqlx::query("UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-2 hours') WHERE conversation_id=?")
        .bind(old.to_string()).execute(&store.pool).await.unwrap();
    let key = SidebarKey::V2(hidden.clone());
    store
        .set_sidebar_hidden(case.browser(), owner, &key, true, None)
        .await
        .unwrap();
    sqlx::query("INSERT INTO restricted_threads(conversation_id,owner_id,enabled,revision,policy_json,session_id,updated_at_ms)
        VALUES(?,?,1,1,'{}','synthetic-restricted',0)")
        .bind(restricted.to_string()).bind(owner.to_string()).execute(&store.pool).await.unwrap();
    // The settings and the older route are the same choice.
    update(&case, &opted_out, Some(false), None).await;
    let joined = case.conversation("Joined").await;
    store
        .ledger_enroll(case.browser(), owner, &joined, true)
        .await
        .unwrap();
    let policy = store.task_center_enrollment_policy(case.browser(), owner, &joined);
    assert_eq!(policy.await.unwrap().footer_mode, FooterMode::Off);
    let left = case.conversation("Left").await;
    store
        .ledger_enroll(case.browser(), owner, &left, false)
        .await
        .unwrap();
    let limits = LedgerSystemLimits {
        per_hour: 2,
        per_day: 5,
        max_hops: 1,
    };
    store
        .set_ledger_system_limits(case.browser(), owner, &old, Some(&limits))
        .await
        .unwrap();
    let outside = async || {
        let today = store.today(case.browser(), owner, &[]).await.unwrap();
        let rows = today.not_in_list.unwrap().into_iter();
        rows.map(|row| (row.conversation.title.unwrap(), row.opted_out))
            .collect::<Vec<_>>()
    };
    assert!(outside().await.contains(&("New".into(), false)));

    assert_eq!(
        store.ledger_take_in_chats().await.unwrap(),
        3,
        "New, Old and the owner's own chat"
    );
    assert_eq!(store.ledger_take_in_chats().await.unwrap(), 0);
    let mut out = outside().await;
    out.sort();
    assert_eq!(out, [("Left".into(), true), ("Opted-out".into(), true)]);
    for (chat, kept) in [(&new, false), (&old, true)] {
        let view = store.ledger_system_limits(case.browser(), owner, chat);
        assert_eq!(view.await.unwrap().limits == limits, kept);
    }
    // The first message of a new chat counts; the history of an old one does not.
    for (chat, floor) in [(&new, 0), (&old, 1)] {
        let (found, since, first): (i64, i64, i64) = sqlx::query_as(
            "SELECT p.binding_floor,n.enrolled_ms,CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER)
             FROM ledger_enrollments n JOIN ledger_enrollment_policy p USING(owner_id,conversation_id)
             JOIN events e ON e.conversation_id=n.conversation_id AND e.kind='message_accepted'
             WHERE n.conversation_id=?",
        )
        .bind(chat.to_string())
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!((found, since < first), (floor, floor == 0));
        let policy = store
            .task_center_enrollment_policy(case.browser(), owner, chat)
            .await
            .unwrap();
        assert!(policy.enrolled);
        assert_eq!(policy.system_caps_zero_at_enrollment, chat == &new);
        assert_eq!(
            policy.footer_mode,
            FooterMode::Off,
            "the chat looks the same"
        );
    }
    for chat in [&hidden, &restricted] {
        assert!(!store
            .ledger_enrollment(case.browser(), owner, chat)
            .await
            .unwrap());
    }

    update(&case, &opted_out, Some(true), None).await;
    assert_eq!(store.ledger_take_in_chats().await.unwrap(), 1);
    assert_eq!(outside().await, [("Left".into(), true)]);
    let lifted = store.task_center_enrollment_policy(case.browser(), owner, &opted_out);
    assert_eq!(lifted.await.unwrap().footer_mode, FooterMode::Off);
    case.finish().await;
}

async fn joined(case: &LedgerCase, chat: &ConversationId) -> bool {
    let joined = case
        .store()
        .ledger_enrollment(case.browser(), case.owner(), chat);
    joined.await.unwrap()
}

#[tokio::test]
async fn a_whatsapp_chat_joins_with_its_owner_binding() {
    let case = LedgerCase::new().await;
    let (store, owner) = (case.store(), case.owner().to_string());
    let chat = case.conversation("Group").await;
    sqlx::query("INSERT INTO whatsapp_chat_provisions(owner_id,request_key,conversation_id,name,v1_thread_id,
        remote_thread_id,stage,created_at_ms,updated_at_ms) VALUES(?,?,?,'Group','synthetic-thread',?,0,1,1)")
        .bind(&owner).bind(Uuid::new_v4().to_string()).bind(chat.to_string()).bind(Uuid::new_v4().to_string())
        .execute(&store.pool).await.unwrap();
    store.ledger_take_in_chats().await.unwrap();
    assert!(!joined(&case, &chat).await, "no binding yet");
    for sql in [
        "INSERT INTO whatsapp_transport_accounts(account_id,peer_id) VALUES('account','peer')",
        "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id,pending_limit)
         SELECT 'binding','account','chat','group',owner_id,conversation_id,1 FROM whatsapp_chat_provisions",
        "INSERT INTO whatsapp_ingress_aliases(binding_id,sender_id,participant_id,role,label)
         VALUES('binding','sender','participant','owner','Owner')",
    ] {
        sqlx::query(sql).execute(&store.pool).await.unwrap();
    }
    store.ledger_take_in_chats().await.unwrap();
    assert!(!joined(&case, &chat).await, "the binding is paused");
    sqlx::query("UPDATE whatsapp_ingress_bindings SET state='enabled'")
        .execute(&store.pool)
        .await
        .unwrap();
    assert_eq!(store.ledger_take_in_chats().await.unwrap(), 1);
    assert!(joined(&case, &chat).await, "before its first message");
    case.finish().await;
}

async fn made_here(case: &LedgerCase, name: &str) -> ConversationId {
    let (store, owner) = (case.store(), case.owner().to_string());
    let chat = case.conversation(name).await;
    let binding = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO whatsapp_chat_provisions(owner_id,request_key,conversation_id,name,v1_thread_id,
        remote_thread_id,stage,created_at_ms,updated_at_ms) VALUES(?,?,?,?,?,?,0,1,1)")
        .bind(&owner).bind(Uuid::new_v4().to_string()).bind(chat.to_string()).bind(name)
        .bind(format!("synthetic-{binding}")).bind(&binding)
        .execute(&store.pool).await.unwrap();
    sqlx::query("INSERT OR IGNORE INTO whatsapp_transport_accounts(account_id,peer_id) VALUES('account','peer')")
        .execute(&store.pool).await.unwrap();
    sqlx::query("INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id,
        pending_limit,state) VALUES(?,'account',?,'group',?,?,1,'enabled')")
        .bind(&binding).bind(format!("{binding}@g.us")).bind(&owner).bind(chat.to_string())
        .execute(&store.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO whatsapp_ingress_aliases(binding_id,sender_id,participant_id,role,label)
        VALUES(?,'sender','participant','owner','Owner')",
    )
    .bind(&binding)
    .execute(&store.pool)
    .await
    .unwrap();
    chat
}

/// ORK-1169: a chat of "New WhatsApp chat" looked different from the others.
#[tokio::test]
async fn a_new_whatsapp_chat_made_here_starts_with_the_footer() {
    let case = LedgerCase::new().await;
    let (store, owner) = (case.store(), case.owner());
    let silent = made_here(&case, "Silent").await;
    let young = made_here(&case, "Young").await;
    let old = made_here(&case, "Old").await;
    let chosen = made_here(&case, "Chosen").await;
    for chat in [&young, &old] {
        case.message(chat, "first", "Hello", Some(InputAuthor::Owner), true)
            .await;
    }
    sqlx::query("UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-2 hours') WHERE conversation_id=?")
        .bind(old.to_string()).execute(&store.pool).await.unwrap();
    update(&case, &chosen, Some(false), Some(FooterMode::Off)).await;
    update(&case, &chosen, Some(true), None).await;
    store.ledger_take_in_chats().await.unwrap();
    for (chat, footer, why) in [
        (&silent, FooterMode::Compact, "before its first message"),
        (&young, FooterMode::Compact, "with its first message"),
        (&old, FooterMode::Off, "an old chat keeps its look"),
        (&chosen, FooterMode::Off, "the owner's choice stays"),
    ] {
        let policy = store
            .task_center_enrollment_policy(case.browser(), owner, chat)
            .await
            .unwrap();
        assert!(policy.enrolled, "{why}");
        assert_eq!(policy.footer_mode, footer, "{why}");
        let line = store.ledger_task_line(owner, chat).await.unwrap();
        assert_eq!(line, footer == FooterMode::Compact, "{why}");
        assert!(policy.system_caps_zero_at_enrollment, "{why}");
    }
    case.finish().await;
}

/// The owner decides between the scan and the write.
#[tokio::test]
async fn a_chat_that_stopped_qualifying_after_the_scan_is_not_taken_in() {
    let case = LedgerCase::new().await;
    let (store, owner) = (case.store(), case.owner());
    let opted_out = case.conversation("Opted-out").await;
    let hidden = case.conversation("Hidden").await;
    update(&case, &opted_out, Some(false), None).await;
    let key = SidebarKey::V2(hidden.clone());
    store
        .set_sidebar_hidden(case.browser(), owner, &key, true, None)
        .await
        .unwrap();
    for chat in [&opted_out, &hidden] {
        let (me, id) = (owner.to_string(), chat.to_string());
        assert!(!store.take_in_chat(&me, &id).await.unwrap());
        assert!(!joined(&case, chat).await);
    }
    let limits: i64 = sqlx::query_scalar("SELECT count(*) FROM ledger_system_limits")
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert_eq!(limits, 0);
    case.finish().await;
}

/// Zeros Core wrote carry no time, zeros the owner saved do.
#[tokio::test]
async fn limits_nobody_chose_are_told_apart_from_the_owners_own() {
    let case = LedgerCase::new().await;
    let (store, owner, browser) = (case.store(), case.owner(), case.browser());
    let chat = case.conversation("New").await;
    case.running_turn(&chat, "first").await;
    store.ledger_take_in_chats().await.unwrap();
    let saved = async || -> (i64, i64) {
        sqlx::query_as(
            "SELECT per_hour,updated_ms FROM ledger_system_limits WHERE conversation_id=?",
        )
        .bind(chat.to_string())
        .fetch_one(&store.pool)
        .await
        .unwrap()
    };
    assert_eq!(saved().await, (0, 0));
    // The policy is rewritten, and the chat leaves and joins again.
    update(&case, &chat, None, Some(FooterMode::Compact)).await;
    for enrolled in [false, true] {
        store
            .ledger_enroll(browser, owner, &chat, enrolled)
            .await
            .unwrap();
    }
    store.ledger_take_in_chats().await.unwrap();
    assert_eq!(saved().await, (0, 0));
    let zeros = LedgerSystemLimits {
        per_hour: 0,
        per_day: 0,
        max_hops: 0,
    };
    store
        .set_ledger_system_limits(browser, owner, &chat, Some(&zeros))
        .await
        .unwrap();
    let (_, chosen) = saved().await;
    assert!(chosen > 0);
    // Joining again leaves his choice alone.
    sqlx::query("DELETE FROM ledger_enrollments")
        .execute(&store.pool)
        .await
        .unwrap();
    store.ledger_take_in_chats().await.unwrap();
    assert_eq!(saved().await, (0, chosen));
    case.finish().await;
}

/// Everything that reaches a chat or starts a turn is a row in one of these.
async fn effects(case: &LedgerCase) -> Vec<(&'static str, i64)> {
    let mut found = Vec::new();
    for table in [
        "messages",
        "events",
        "outbox",
        "conversation_posts",
        "execution_window_queue",
        "production_runs",
        "ledger_requests",
        "ledger_continuations",
        "ledger_system_continuations",
    ] {
        let sql = format!("SELECT count(*) FROM {table}");
        let count = sqlx::query_scalar(&sql).fetch_one(&case.store().pool).await;
        found.push((table, count.unwrap()));
    }
    found
}

/// Every pass of the ledger observer, more than once.
async fn passes(case: &LedgerCase) {
    let store = case.store();
    for _ in 0..3 {
        store.ledger_observe(50).await.unwrap();
        store.ledger_take_in_chats().await.unwrap();
        store.ledger_reconcile_turns(50).await.unwrap();
        store.ledger_bind_owner_messages(50).await.unwrap();
        store.ledger_rebind(50).await.unwrap();
    }
}

#[tokio::test]
async fn joining_the_list_sends_nothing_and_starts_no_turn() {
    let case = LedgerCase::new().await;
    let store = case.store();
    // A chat with a finished turn, one whose turn failed, one that works.
    let done = case.conversation("Done").await;
    let failed = case.conversation("Failed").await;
    let works = case.conversation("Works").await;
    for chat in [&done, &failed, &works] {
        case.running_turn(chat, "before").await;
    }
    case.finish_turn(&done, "before").await;
    case.fail_turn(&failed).await;
    let before = effects(&case).await;
    passes(&case).await;
    for chat in [&done, &failed, &works] {
        let joined = store.ledger_enrollment(case.browser(), case.owner(), chat);
        assert!(joined.await.unwrap());
    }
    assert_eq!(effects(&case).await, before, "joining alone");

    // The turn that was running when its chat joined, and the next one, end
    // like in any chat: nothing follows them and no footer goes out.
    case.finish_turn(&works, "before").await;
    case.running_turn(&done, "after").await;
    case.finish_turn(&done, "after").await;
    let before = effects(&case).await;
    passes(&case).await;
    assert_eq!(effects(&case).await, before, "after a turn");
    for chat in [&done, &failed, &works] {
        let (adapter, owner) = (case.adapter(), case.owner());
        let footer = store.ledger_whatsapp_footer(adapter, owner, chat, "Finished.");
        assert!(footer.await.unwrap().is_none());
    }
    case.finish().await;
}
