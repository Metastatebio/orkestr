//! An approval counts in the owner's own words: the agent names the message,
//! the server checks who wrote it, when, and that it does not say otherwise.
use super::tests_binding::{choice, link, pass, quoting, quoting_sent, responses};
use super::tests_fixture::*;
use super::*;
use orkestr_v2_contracts::InputAuthor;
use std::time::Duration;

const OWNER: Option<InputAuthor> = Some(InputAuthor::Owner);

fn answer(decision: ApprovalDecision, digest: char) -> ResponseValue {
    ResponseValue::Approval {
        decision,
        action_digest: digest.to_string().repeat(64),
        note: Some("the agent's reading".into()),
    }
}

fn yes(request: &RequestRef, digest: char, message: Uuid) -> LedgerCommand {
    bind(
        request.id,
        request.revision,
        answer(ApprovalDecision::Approve, digest),
        message,
    )
}

fn refused(code: &'static str) -> Result<LedgerReceipt> {
    Err(ResourceError::Conflict(code))
}

/// Turns an admitted message into one of Core's own WhatsApp intake: no
/// session, but an admitted event of the conversation's binding. The owner
/// typed it in the next second, since WhatsApp knows no finer time.
async fn native(lab: &Lab, message: Uuid) {
    let mut c = lab.store().pool.acquire().await.unwrap();
    let id = message.to_string();
    let run = |sql: &'static str| sqlx::query(sql);
    run("PRAGMA foreign_keys=OFF")
        .execute(&mut *c)
        .await
        .unwrap();
    run("DROP TRIGGER IF EXISTS message_request_sources_no_delete")
        .execute(&mut *c)
        .await
        .unwrap();
    run("DELETE FROM message_request_sources WHERE message_id=?")
        .bind(&id)
        .execute(&mut *c)
        .await
        .unwrap();
    run("INSERT OR IGNORE INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id,pending_limit)
         SELECT 'binding-'||conversation_id,'synthetic','chat-'||conversation_id,'group',owner_id,conversation_id,8 FROM messages WHERE id=?")
        .bind(&id).execute(&mut *c).await.unwrap();
    run("INSERT INTO whatsapp_ingress_events(binding_id,event_id,provider_message_id,sequence,kind,sender_id,participant_id,author_role,author_label,from_me,expects_media,accepted_epoch,grant_generation,observed_at_ms,state,metadata_sha256,content_sha256,receipt_json,message_id,accepted_event_id)
         SELECT 'binding-'||m.conversation_id,m.id,m.id,printf('%019d',m.sequence),'message','sender','participant','owner','Owner',0,0,printf('%019d',1),1,printf('%019d',(unixepoch(e.occurred_at)+1)*1000),'admitted',?2,?2,'{}',m.id,e.id
         FROM messages m JOIN events e ON e.message_id=m.id AND e.kind='message_accepted' WHERE m.id=?1")
        .bind(&id).bind("0".repeat(64)).execute(&mut *c).await.unwrap();
    run("PRAGMA foreign_keys=ON")
        .execute(&mut *c)
        .await
        .unwrap();
}

/// Until the next change is later than everything typed so far.
async fn a_moment() {
    tokio::time::sleep(Duration::from_millis(2100)).await;
}

/// A turn that ends with a reply, so the owner has seen the open requests.
async fn shown(lab: &mut Lab, key: &str) {
    lab.message(key, "Go on", OWNER).await;
    lab.next_turn(&format!("turn-{key}")).await;
}

#[tokio::test]
async fn the_explicit_form_binds_from_the_native_whatsapp_intake() {
    let lab = Lab::new().await;
    let task = lab.task("send").await;
    let request = lab.open("a1", approval("send", Some(task), 'a')).await;
    let message = lab
        .message("ok", "[WhatsApp: Group]\n\nR-1 approve", OWNER)
        .await;
    native(&lab, message).await;
    assert_eq!(pass(lab.store()).await, 1);
    let (binding, bound, response) = link(lab.store(), message).await.unwrap();
    assert_eq!(binding, "explicit_ref");
    assert_eq!(bound, Some(request.id.to_string()));
    assert!(response.is_some());
    assert_eq!(
        lab.detail(task).await.requests[0].state,
        RequestState::Satisfied
    );
    lab.finish().await;
}

/// The owner's own WhatsApp message in the conversation.
async fn said(lab: &Lab, key: &str, words: &str) -> Uuid {
    let message = lab.message(key, words, OWNER).await;
    native(lab, message).await;
    message
}

/// A WhatsApp message of Core that WhatsApp had taken at `taken`, or not yet.
async fn sent(lab: &Lab, conversation: &ConversationId, text: &str, taken: Option<i64>) {
    let mut c = lab.store().pool.acquire().await.unwrap();
    let id = Uuid::new_v4().to_string();
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *c)
        .await
        .unwrap();
    sqlx::query("INSERT INTO whatsapp_sends(send_id,binding_id,binding_generation,permission_revision,automatic_reply_input_id,owner_id,conversation_id,account_id,chat_id,chat_kind,source_effect_id,part_index,sequence,action_json,action_sha256,state,created_ms,updated_ms)
         SELECT ?1,'egress',1,0,?1,?2,?3,'synthetic','chat','group',?1,0,1+(SELECT count(*) FROM whatsapp_sends),json_object('type','message','text',?4),?5,'accepted',?6,?6")
        .bind(&id).bind(lab.case.owner().to_string()).bind(conversation.to_string()).bind(text)
        .bind("0".repeat(64)).bind(now_ms()).execute(&mut *c).await.unwrap();
    sqlx::query("INSERT INTO whatsapp_send_attempts(attempt_id,send_id,attempt_number,account_id,chat_id,sender_epoch,provider_message_id,state,created_ms,updated_ms) VALUES(?1,?1,1,'synthetic','chat',1,?1,'accepted',1,1)")
        .bind(&id).execute(&mut *c).await.unwrap();
    if let Some(taken) = taken {
        sqlx::query("INSERT INTO whatsapp_send_evidence(evidence_id,account_id,chat_id,observed_epoch,provider_message_id,attempt_id,kind,outcome,observation_json,observed_ms,received_ms) VALUES(?1,'synthetic','chat',1,?1,?1,'receipt','accepted','{}',?2,?2)")
            .bind(&id).bind(taken).execute(&mut *c).await.unwrap();
    }
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *c)
        .await
        .unwrap();
}

#[tokio::test]
async fn one_answer_in_plain_words_settles_every_request_it_covers() {
    let mut lab = Lab::new().await;
    let task = lab.task("send").await;
    let mut open = Vec::new();
    for (key, digest) in [("one", 'a'), ("two", 'b'), ("three", 'c')] {
        open.push((
            lab.open(key, approval(key, Some(task), digest)).await,
            digest,
        ));
    }
    shown(&mut lab, "seen").await;
    let words = "[WhatsApp: Owner]\n\nOwner: Approve them all";
    let message = said(&lab, "all", words).await;
    pass(lab.store()).await;
    assert_eq!(responses(&lab, message).await, 0);
    lab.next_turn("turn-all").await;
    for (request, digest) in &open {
        let mut command = yes(request, *digest, message);
        if let LedgerCommand::RequestBindMessage(bind) = &mut command {
            bind.covers_several = true;
        }
        let receipt = lab.agent(&format!("b-{digest}"), command).await.unwrap();
        assert!(receipt.applied);
    }
    let detail = lab.detail(task).await;
    assert!(detail
        .requests
        .iter()
        .all(|request| request.state == RequestState::Satisfied));
    let stored = &detail.responses[0];
    assert_eq!(stored.source_message_id, Some(message));
    assert_eq!(stored.binding, Some(MessageBinding::AgentProposed));
    // The owner's words, never the agent's note.
    assert!(
        matches!(&stored.value, ResponseValue::Approval { note: Some(note), .. } if note == "Approve them all")
    );
    lab.finish().await;
}

#[tokio::test]
async fn an_older_answer_from_another_chat_counts_and_the_running_turn_goes_on() {
    let mut lab = Lab::new().await;
    let task = lab.task("send").await;
    let request = lab.open("a1", approval("send", Some(task), 'a')).await;
    shown(&mut lab, "seen").await;
    let other = lab.case.conversation("Other").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let message = lab
        .case
        .message(&other, "there", "Yes, send that one", OWNER, true)
        .await;
    native(&lab, message).await;
    shown(&mut lab, "later").await;
    let receipt = lab.agent("b1", yes(&request, 'a', message)).await.unwrap();
    assert!(receipt.applied);
    let carried = receipt.continuation.unwrap();
    assert_eq!(carried.message_id, Some(lab.input));
    lab.finish().await;
}

#[tokio::test]
async fn what_is_not_the_owners_answer_approves_nothing() {
    let mut lab = Lab::new().await;
    let request = lab.open("a1", approval("send", None, 'a')).await;
    let other = lab.open("a2", approval("publish", None, 'b')).await;
    // Written while the turn that opened the request still ran.
    let unseen = said(&lab, "unseen", "yes").await;
    a_moment().await;
    lab.next_turn("turn-2").await;
    assert_eq!(
        lab.agent("b0", yes(&request, 'a', unseen)).await,
        refused("ledger_source_too_old")
    );
    for (key, words, author, code) in [
        (
            "member",
            "yes",
            Some(InputAuthor::Member),
            "ledger_source_not_owner",
        ),
        (
            "relay",
            "yes",
            Some(InputAuthor::V1Agent),
            "ledger_source_not_owner",
        ),
        ("unknown", "yes", None, "ledger_source_not_owner"),
        ("no", "No, leave it.", OWNER, "ledger_binding_unsupported"),
        ("nein", "nein", OWNER, "ledger_binding_unsupported"),
        ("named", "2 is fine", OWNER, "ledger_binding_ambiguous"),
        ("ref", "R-2 yes", OWNER, "ledger_binding_ambiguous"),
    ] {
        let message = lab.message(key, words, author).await;
        if author == OWNER {
            native(&lab, message).await;
        }
        assert_eq!(
            lab.agent(&format!("b-{key}"), yes(&request, 'a', message))
                .await,
            refused(code),
            "{key}"
        );
    }
    // A timer or API input that carries the owner role is not typed.
    let machine = lab
        .case
        .message(&lab.c, "machine", "yes", OWNER, false)
        .await;
    assert_eq!(
        lab.agent("b-machine", yes(&request, 'a', machine)).await,
        refused("ledger_source_not_owner")
    );
    // Nor is the text of a connector with its own service session.
    let connector = lab.message("connector", "yes", OWNER).await;
    assert_eq!(
        lab.agent("b-connector", yes(&request, 'a', connector))
            .await,
        refused("ledger_source_not_owner")
    );
    assert_eq!(lab.count("SELECT count(*) FROM ledger_responses").await, 0);
    // A bare yes is one answer.
    let bare = said(&lab, "bare", "ok").await;
    assert!(
        lab.agent("b1", yes(&request, 'a', bare))
            .await
            .unwrap()
            .applied
    );
    // An answer settles one request, in any words, unless the agent says that
    // it covers several.
    let again = lab.agent("b2", yes(&other, 'b', bare)).await.unwrap();
    assert!(!again.applied && again.response.is_none());
    assert_eq!(again.note.as_deref(), Some("already_used_for_R-1"));
    let mut several = yes(&other, 'b', bare);
    if let LedgerCommand::RequestBindMessage(bind) = &mut several {
        bind.covers_several = true;
    }
    assert!(lab.agent("b3", several).await.unwrap().applied);
    lab.finish().await;
}

#[tokio::test]
async fn a_revised_request_needs_an_answer_to_its_new_text() {
    let mut lab = Lab::new().await;
    let first = lab.open("a1", approval("send", None, 'a')).await;
    shown(&mut lab, "seen").await;
    let message = said(&lab, "ok", "Sure, go ahead").await;
    a_moment().await;
    let revised = lab.open("a2", approval("send", None, 'b')).await;
    assert_eq!((revised.id, revised.revision), (first.id, 2));
    assert_eq!(
        lab.agent("b1", yes(&revised, 'b', message)).await,
        refused("ledger_source_too_old")
    );
    shown(&mut lab, "again").await;
    let no = said(&lab, "no", "Lass das lieber").await;
    let wrong = lab.agent("b2", yes(&revised, 'a', no)).await;
    assert!(wrong.map_or(true, |receipt| !receipt.applied));
    let decline = bind(revised.id, 2, answer(ApprovalDecision::Decline, 'b'), no);
    assert!(lab.agent("b3", decline).await.unwrap().applied);
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_requests WHERE state='declined'")
            .await,
        1
    );
    lab.finish().await;
}

#[tokio::test]
async fn an_answer_to_a_posted_list_covers_what_its_clipped_quote_leaves_out() {
    let mut lab = Lab::new().await;
    let first = lab.open("a1", approval("send", None, 'a')).await;
    lab.open("a2", approval("publish", None, 'b')).await;
    shown(&mut lab, "seen").await;
    let quote = "I passed on your answer to R-2. Still open: the first\u{2026}";
    let bare = quoting(&lab, "bare", "yes", quote, true).await;
    native(&lab, bare).await;
    assert_eq!(
        lab.agent("b1", yes(&first, 'a', bare)).await,
        refused("ledger_binding_ambiguous")
    );
    let words = "Approve the ones waiting for approval";
    let list = quoting(&lab, "list", words, quote, true).await;
    native(&lab, list).await;
    assert!(
        lab.agent("b2", yes(&first, 'a', list))
            .await
            .unwrap()
            .applied
    );
    lab.finish().await;
}

#[tokio::test]
async fn a_native_group_answer_is_read_without_its_name() {
    let mut lab = Lab::new().await;
    let first = lab.open("a1", approval("send", None, 'a')).await;
    let second = lab.open("a2", approval("publish", None, 'b')).await;
    shown(&mut lab, "seen").await;
    let no = said(&lab, "no", "[WhatsApp: Owner]\n\nOwner: 1 no").await;
    assert_eq!(
        lab.agent("b1", yes(&first, 'a', no)).await,
        refused("ledger_binding_unsupported")
    );
    assert_eq!(
        lab.agent("b2", yes(&second, 'b', no)).await,
        refused("ledger_binding_ambiguous")
    );
    lab.finish().await;
}

#[tokio::test]
async fn an_answer_with_the_plain_number_closes_the_card_after_a_general_one() {
    for words in ["107 yes", "Approve 107"] {
        let mut lab = Lab::new().await;
        let first = lab.open("a1", approval("send", None, 'a')).await;
        let second = lab.open("a2", approval("publish", None, 'b')).await;
        sqlx::query("UPDATE ledger_requests SET number=107 WHERE id=?")
            .bind(second.id.to_string())
            .execute(&lab.store().pool)
            .await
            .unwrap();
        shown(&mut lab, "seen").await;
        let all = said(&lab, "all", "Approve them all").await;
        assert!(
            lab.agent("b1", yes(&first, 'a', all))
                .await
                .unwrap()
                .applied
        );
        let words = format!("[WhatsApp: Owner]\n\nOwner: {words}");
        let named = said(&lab, "named", &words).await;
        let receipt = lab.agent("b2", yes(&second, 'b', named)).await.unwrap();
        assert!(receipt.applied, "{words}");
        assert_eq!(
            lab.count("SELECT count(*) FROM ledger_requests WHERE state='satisfied'")
                .await,
            2
        );
        lab.finish().await;
    }
}

#[tokio::test]
async fn the_footer_forms_bind_behind_the_owners_name_in_a_group() {
    let lab = Lab::new().await;
    let day = lab.open("day", ask("day", None)).await;
    let plain = lab.open("plain", ask("plain", None)).await;
    lab.open("format", choice("format", None)).await;
    lab.open("send", approval("send", None, 'a')).await;
    // The first question was asked in a reply of the chat.
    sqlx::query("INSERT INTO ledger_request_sources SELECT id,owner_id,conversation_id,1,'post',id,?,created_ms FROM ledger_requests WHERE id=?")
        .bind("0".repeat(64))
        .bind(day.id.to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let mut said_so = Vec::new();
    for words in ["R-1 answer: Tuesday", "R-2 Tuesday", "R-3 a", "R-4 yes"] {
        let words = format!("[WhatsApp: Owner]\n\nOwner: {words}");
        said_so.push(said(&lab, &format!("m{}", said_so.len()), &words).await);
    }
    pass(lab.store()).await;
    for message in &said_so {
        assert_eq!(responses(&lab, *message).await, 1);
    }
    let texts: Vec<String> = sqlx::query_scalar(
        "SELECT json_extract(value,'$.text') FROM ledger_responses WHERE request_id IN (?,?)",
    )
    .bind(day.id.to_string())
    .bind(plain.id.to_string())
    .fetch_all(&lab.store().pool)
    .await
    .unwrap();
    assert_eq!(texts, ["Tuesday", "Tuesday"]);
    lab.finish().await;
}

#[tokio::test]
async fn on_whatsapp_the_question_must_have_arrived_before_the_answer() {
    let mut lab = Lab::new().await;
    // Core already sends this chat to WhatsApp.
    sent(&lab, &lab.c, "Hello", Some(now_ms())).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let request = lab.open("a1", approval("send", None, 'a')).await;
    shown(&mut lab, "seen").await;
    let unrelated = said(&lab, "unrelated", "Yes, fine").await;
    assert_eq!(
        lab.agent("b1", yes(&request, 'a', unrelated)).await,
        refused("ledger_source_too_old")
    );
    // Queued before the answer, taken by WhatsApp after it.
    let question = "Offer 3\n\n*Which value for send?*";
    sent(&lab, &lab.c, question, None).await;
    let early = said(&lab, "early", "Yes, fine").await;
    sent(&lab, &lab.c, question, Some(now_ms() + 1100)).await;
    assert_eq!(
        lab.agent("b2", yes(&request, 'a', early)).await,
        refused("ledger_source_too_old")
    );
    a_moment().await;
    let later = said(&lab, "later", "Yes, fine").await;
    // Core admitted it late: the time it arrived counts.
    sqlx::query("UPDATE whatsapp_ingress_events SET observed_at_ms=(SELECT observed_at_ms FROM whatsapp_ingress_events WHERE message_id=?) WHERE message_id=?")
        .bind(early.to_string()).bind(later.to_string())
        .execute(&lab.store().pool).await.unwrap();
    assert_eq!(
        lab.agent("b3", yes(&request, 'a', later)).await,
        refused("ledger_source_too_old")
    );
    let good = said(&lab, "good", "Yes, fine").await;
    assert!(
        lab.agent("b4", yes(&request, 'a', good))
            .await
            .unwrap()
            .applied
    );
    lab.finish().await;
}

#[tokio::test]
async fn an_answer_to_an_older_text_approves_nothing_even_with_all() {
    let mut lab = Lab::new().await;
    lab.open("a1", approval("send", None, 'a')).await;
    let before = "2026-01-01T08:00:00Z".to_owned();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let revised = lab.open("a2", approval("send", None, 'b')).await;
    shown(&mut lab, "seen").await;
    let card = "R-1: Which value for send?";
    for (key, words) in [("bare", "yes"), ("all", "Yes, approve them all")] {
        let old = quoting_sent(&lab, key, words, card, true, Some(before.clone())).await;
        native(&lab, old).await;
        // As Core's intake stores the quote of one of its own messages.
        sqlx::query("UPDATE message_reply_to SET reply_to=json_remove(reply_to,'$.message_id') WHERE message_id=?")
            .bind(old.to_string()).execute(&lab.store().pool).await.unwrap();
        assert_eq!(
            lab.agent(&format!("b-{key}"), yes(&revised, 'b', old))
                .await,
            refused("ledger_source_too_old"),
            "{key}"
        );
    }
    for (key, digest, revision, code) in [
        ("old", 'a', 1, "ledger_source_too_old"),
        ("digest", 'a', 2, "ledger_source_too_old"),
    ] {
        let form = format!("R-1@{revision} approve: {}", digest.to_string().repeat(64));
        let form = said(&lab, key, &form).await;
        assert_eq!(
            lab.agent(&format!("b-{key}"), yes(&revised, 'b', form))
                .await,
            refused(code),
            "{key}"
        );
    }
    // WhatsApp took the old card in the second of the revision.
    let known: i64 = sqlx::query_scalar("SELECT max(occurred_ms) FROM ledger_events WHERE entity='request' AND event='request.revised'")
        .fetch_one(&lab.store().pool).await.unwrap();
    sent(&lab, &lab.c, card, Some(known - 1)).await;
    sqlx::query("UPDATE whatsapp_sends SET created_ms=?")
        .bind(known / 1000 * 1000)
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let same = said(&lab, "same", "Yes, fine").await;
    assert_eq!(
        lab.agent("b-same", yes(&revised, 'b', same)).await,
        refused("ledger_source_too_old")
    );
    // Nor does a card count that the intake says is from that second.
    a_moment().await;
    sent(&lab, &lab.c, card, Some(now_ms())).await;
    let second: String =
        sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%SZ',?/1000,'unixepoch')")
            .bind(known)
            .fetch_one(&lab.store().pool)
            .await
            .unwrap();
    let quoted = quoting_sent(&lab, "quoted", "R-1 yes", card, true, Some(second)).await;
    native(&lab, quoted).await;
    sqlx::query("UPDATE message_reply_to SET reply_to=json_remove(reply_to,'$.message_id') WHERE message_id=?")
        .bind(quoted.to_string()).execute(&lab.store().pool).await.unwrap();
    assert_eq!(
        lab.agent("b-quoted", yes(&revised, 'b', quoted)).await,
        refused("ledger_source_too_old")
    );
    pass(lab.store()).await;
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_requests WHERE state='open'")
            .await,
        1
    );
    // Without a sign of the revision there is no refusal.
    let unknown = quoting(&lab, "unknown", "yes", card, true).await;
    native(&lab, unknown).await;
    assert!(
        lab.agent("b-unknown", yes(&revised, 'b', unknown))
            .await
            .unwrap()
            .applied
    );
    lab.finish().await;
}

#[tokio::test]
async fn one_message_can_approve_one_request_and_refuse_another() {
    let mut lab = Lab::new().await;
    let first = lab.open("a1", approval("send", None, 'a')).await;
    let second = lab.open("a2", approval("publish", None, 'b')).await;
    shown(&mut lab, "seen").await;
    for (n, words) in [
        "1- yes 2- no",
        "1. yes\n2. no",
        "yes to 1, no to 2",
        "R-2 no, R-1 yes",
        "all except 2",
    ]
    .into_iter()
    .enumerate()
    {
        let message = said(&lab, &format!("m{n}"), words).await;
        assert_eq!(
            lab.agent(&format!("b{n}"), yes(&second, 'b', message))
                .await,
            refused("ledger_binding_unsupported"),
            "{words}"
        );
    }
    let only = said(&lab, "only", "R-2 only, no others").await;
    assert_eq!(
        lab.agent("b-only", yes(&first, 'a', only)).await,
        refused("ledger_binding_ambiguous")
    );
    let both = said(&lab, "both", "1- yes 2- no").await;
    assert!(
        lab.agent("b-first", yes(&first, 'a', both))
            .await
            .unwrap()
            .applied
    );
    let decline = bind(second.id, 1, answer(ApprovalDecision::Decline, 'b'), both);
    assert!(!lab.agent("b-once", decline.clone()).await.unwrap().applied);
    let LedgerCommand::RequestBindMessage(mut decline) = decline else {
        unreachable!()
    };
    decline.covers_several = true;
    let decline = LedgerCommand::RequestBindMessage(decline);
    assert!(lab.agent("b-second", decline).await.unwrap().applied);
    lab.finish().await;
}

#[tokio::test]
async fn a_yes_with_a_question_counts_and_a_polite_no_does_not() {
    let mut lab = Lab::new().await;
    for n in 0..4 {
        lab.open(&format!("a{n}"), approval(&format!("send{n}"), None, 'a'))
            .await;
    }
    shown(&mut lab, "seen").await;
    let requests: Vec<String> =
        sqlx::query_scalar("SELECT id FROM ledger_requests ORDER BY number")
            .fetch_all(&lab.store().pool)
            .await
            .unwrap();
    let id = |at: usize| LedgerRequestId(Uuid::parse_str(&requests[at]).unwrap());
    let approve = || answer(ApprovalDecision::Approve, 'a');
    for (n, words) in [
        "No thanks",
        "Nein danke",
        "Hayır, teşekkürler",
        "yok teşekkürler",
    ]
    .into_iter()
    .enumerate()
    {
        let message = said(&lab, &format!("no{n}"), words).await;
        assert_eq!(
            lab.agent(&format!("n{n}"), bind(id(0), 1, approve(), message))
                .await,
            refused("ledger_binding_unsupported"),
            "{words}"
        );
    }
    for (n, words) in [
        "Yes, can you send it now?",
        "Go ahead \u{2014} can you send it now?",
        "Ja kannst du es jetzt senden?",
        "Evet, şimdi gönderebilir misin?",
    ]
    .into_iter()
    .enumerate()
    {
        let message = said(&lab, &format!("yes{n}"), words).await;
        assert!(
            lab.agent(&format!("y{n}"), bind(id(n), 1, approve(), message))
                .await
                .unwrap()
                .applied,
            "{words}"
        );
    }
    lab.finish().await;
}

#[tokio::test]
async fn the_agent_of_the_answering_chat_records_it_for_the_asking_chat() {
    let mut lab = Lab::new().await;
    let task = lab.task("send").await;
    let request = lab.open("a1", approval("send", Some(task), 'a')).await;
    // An answer names a request by its number alone, here R-79.
    sqlx::query("UPDATE ledger_requests SET number=79")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    shown(&mut lab, "seen").await;
    let other = lab.case.conversation("Other").await;
    let grant = lab.case.grant(&other).await;
    lab.case
        .message(&other, "there", "79 yes", OWNER, true)
        .await;
    lab.case.run_queued_turn(&other, "there").await;
    let (_, message) = lab.case.running_run(&other).await;
    native(&lab, message).await;
    let record = |id: &str, message: Uuid| env(id, yes(&request, 'a', message));
    let bind = |command| {
        let (store, grant, other) = (lab.store(), &grant, &other);
        async move { store.ledger_agent_command(grant, other, &command).await }
    };
    assert_eq!(
        bind(record("b0", message)).await,
        refused("ledger_not_enrolled")
    );
    lab.store()
        .ledger_enroll(lab.case.browser(), lab.case.owner(), &other, true)
        .await
        .unwrap();
    let seen = lab.store().ledger_agent_snapshot(&grant, &other).await;
    let seen = seen.unwrap().named_elsewhere;
    assert_eq!(seen.iter().map(|r| r.id).collect::<Vec<_>>(), [request.id]);
    // Only for a message of its own chat.
    let elsewhere = said(&lab, "own", "Yes").await;
    assert_eq!(
        bind(record("b1", elsewhere)).await,
        Err(ResourceError::NotFound)
    );
    let receipt = bind(record("b2", message)).await.unwrap();
    assert!(receipt.applied);
    let continuation = receipt.continuation.unwrap();
    assert_eq!(continuation.state, ContinuationState::Queued);
    let input: (String, String, i64) = sqlx::query_as(
        "SELECT m.conversation_id,m.text,(SELECT count(*) FROM execution_window_queue q WHERE q.message_id=m.id AND q.state='queued') FROM messages m WHERE m.id=?",
    )
    .bind(continuation.message_id.unwrap().to_string())
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    assert_eq!((input.0, input.2), (lab.c.to_string(), 1));
    assert!(input.1.starts_with("[Task ledger] Answer to R-79"));
    // The other chat's run did none of the task's work, and once is enough.
    let foreign = format!("SELECT count(*) FROM ledger_task_runs t JOIN production_runs r ON r.id=t.run_id WHERE r.conversation_id='{other}'");
    assert_eq!(lab.count(&foreign).await, 0);
    let again = lab.agent("b3", yes(&request, 'a', message)).await.unwrap();
    assert!(!again.applied);
    assert_eq!(
        again.response.unwrap().validation,
        ResponseValidation::Duplicate
    );
    lab.finish().await;
}

#[tokio::test]
async fn a_no_in_any_words_never_continues_continuous_work() {
    let mut lab = Lab::new().await;
    let request = lab.open("a1", approval("send", None, 'a')).await;
    let key = format!("{CONTINUOUS_NO_PROGRESS_REQUEST}test");
    sqlx::query("UPDATE ledger_requests SET request_key=? WHERE id=?")
        .bind(key)
        .bind(request.id.to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
    shown(&mut lab, "seen").await;
    let no = said(&lab, "no", "Nein, lass das").await;
    let decline = bind(request.id, 1, answer(ApprovalDecision::Decline, 'a'), no);
    let receipt = lab.agent("b1", decline).await.unwrap();
    assert!(receipt.applied && receipt.continuation.is_none());
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_continuations").await,
        0
    );
    lab.finish().await;
}

#[tokio::test]
async fn the_automatic_binder_takes_approvals_only_from_what_the_owner_typed_in_time() {
    let lab = Lab::new().await;
    lab.open("a1", approval("send", None, 'a')).await;
    let before = now_ms();
    // A connector with its own service session writes as the owner.
    lab.message("connector", "[WhatsApp: Group]\n\nR-1 approve", OWNER)
        .await;
    a_moment().await;
    lab.open("a2", approval("send", None, 'b')).await;
    // Typed before the new text, admitted after an outage.
    let late = said(&lab, "late", "[WhatsApp: Group]\n\nR-1 approve").await;
    sqlx::query("UPDATE whatsapp_ingress_events SET observed_at_ms=? WHERE message_id=?")
        .bind(format!("{before:019}"))
        .bind(late.to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
    pass(lab.store()).await;
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_requests WHERE state='open'")
            .await,
        1
    );
    let now = said(&lab, "now", "[WhatsApp: Group]\n\nR-1 approve").await;
    pass(lab.store()).await;
    assert_eq!(responses(&lab, now).await, 1);
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_requests WHERE state='satisfied'")
            .await,
        1
    );
    lab.finish().await;
}

#[tokio::test]
async fn an_answer_of_the_own_chat_queues_no_second_turn() {
    let mut lab = Lab::new().await;
    let task = lab.task("send").await;
    let first = lab.open("a1", approval("send", Some(task), 'a')).await;
    shown(&mut lab, "seen").await;
    let message = said(&lab, "one", "Yes, fine").await;
    assert!(
        lab.agent("b1", yes(&first, 'a', message))
            .await
            .unwrap()
            .applied
    );
    // An earlier answer could not run because the queue was full.
    sqlx::query("UPDATE ledger_continuations SET state='held',hold='queue_full',message_id=NULL")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let second = lab.open("a2", approval("publish", Some(task), 'b')).await;
    shown(&mut lab, "again").await;
    let queued = "SELECT count(*) FROM messages WHERE request_key GLOB 'ledger:*'";
    let message = said(&lab, "two", "Go ahead").await;
    let receipt = lab.agent("b2", yes(&second, 'b', message)).await.unwrap();
    assert!(receipt.applied);
    let carried = receipt.continuation.unwrap();
    assert_eq!(
        (carried.state, carried.message_id),
        (ContinuationState::Carried, Some(lab.input))
    );
    // A later Resume has nothing left to deliver.
    let resume = |operation| control(task, operation, None);
    lab.owner("pause", resume(TaskControlOp::Pause))
        .await
        .unwrap();
    lab.owner("resume", resume(TaskControlOp::Resume))
        .await
        .unwrap();
    assert_eq!(lab.count(queued).await, 0);
    lab.finish().await;
}

#[tokio::test]
async fn a_condition_at_the_end_of_a_long_answer_reaches_the_other_chat() {
    let mut lab = Lab::new().await;
    let request = lab.open("a1", approval("send", None, 'a')).await;
    shown(&mut lab, "seen").await;
    let other = lab.case.conversation("Other").await;
    let grant = lab.case.grant(&other).await;
    lab.store()
        .ledger_enroll(lab.case.browser(), lab.case.owner(), &other, true)
        .await
        .unwrap();
    // As long as an input can be.
    let words = format!(
        "Yes, send it. {}Only if it is cheaper.",
        "Some words. ".repeat(2727)
    );
    assert!((32_750..=32_768).contains(&words.len()), "{}", words.len());
    lab.case.message(&other, "there", &words, OWNER, true).await;
    lab.case.run_queued_turn(&other, "there").await;
    let (_, message) = lab.case.running_run(&other).await;
    native(&lab, message).await;
    let receipt = lab
        .store()
        .ledger_agent_command(&grant, &other, &env("b1", yes(&request, 'a', message)))
        .await
        .unwrap();
    let input = receipt.continuation.unwrap().message_id.unwrap();
    let text: String = sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
        .bind(input.to_string())
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
    assert!(text.len() <= 32_768 && text.contains("Approved"));
    assert!(text.contains("Yes, send it.") && text.ends_with("Only if it is cheaper."));
    assert!(text.contains("is left out here"));
    lab.finish().await;
}

fn asking(question: &str) -> orkestr_v2_contracts::ConversationPostRequest {
    orkestr_v2_contracts::ConversationPostRequest {
        request_key: "owner-review-1".into(),
        author: orkestr_v2_contracts::ConversationPostAuthor::Operator,
        label: Some("Approval".into()),
        text: format!("Approval needed: {question} Should it be done?"),
        provider: None,
        model: None,
        reasoning_effort: None,
        include_needs_you_footer: false,
        approval: Some(orkestr_v2_contracts::PostApproval {
            question: question.into(),
            action_digest: "a".repeat(64),
            after_answer: "File owner.approved for this request.".into(),
        }),
    }
}

#[tokio::test]
async fn a_post_that_asks_for_an_approval_opens_its_request() {
    let mut lab = Lab::new().await;
    let other = lab.case.conversation("Other").await;
    let post = |conversation: ConversationId, request| {
        let (store, browser, owner) = (
            lab.store().clone(),
            lab.case.browser().to_owned(),
            lab.case.owner().clone(),
        );
        async move {
            store
                .create_conversation_post(&browser, &owner, &conversation, &request)
                .await
        }
    };
    let asked = asking("Restart the synthetic service.");
    // No request, no post: the broker then asks an operator.
    assert_eq!(
        post(other, asked.clone()).await,
        Err(ResourceError::Conflict("ledger_not_enrolled"))
    );
    let mut hidden = asked.clone();
    hidden.text = "Approval needed.".into();
    assert_eq!(
        post(lab.c.clone(), hidden).await,
        Err(ResourceError::Invalid)
    );
    assert_eq!(
        lab.count("SELECT count(*) FROM conversation_posts").await,
        0
    );
    let first = post(lab.c.clone(), asked.clone()).await.unwrap();
    assert!(first.created);
    let again = post(lab.c.clone(), asked.clone()).await.unwrap();
    assert_eq!((again.created, again.post.id), (false, first.post.id));
    let mut changed = asked.clone();
    changed.approval.as_mut().unwrap().action_digest = "b".repeat(64);
    let mut plain = asked;
    plain.approval = None;
    for request in [changed, plain] {
        assert_eq!(
            post(lab.c.clone(), request).await,
            Err(ResourceError::Conflict("conversation_post_conflict"))
        );
    }
    assert_eq!(lab.count("SELECT count(*) FROM ledger_requests").await, 1);
    // An agent cannot open or revise such a request.
    let key = format!("post-approval:{}", first.post.id);
    assert_eq!(
        lab.agent("a1", LedgerCommand::RequestOpen(approval(&key, None, 'c')))
            .await,
        refused("ledger_question_source_key_reserved")
    );
    shown(&mut lab, "seen").await;
    let snapshot = lab.store().ledger_agent_snapshot(&lab.grant, &lab.c).await;
    let request = snapshot.unwrap().requests.remove(0);
    assert_eq!(request.kind, RequestKind::Approval);
    let message = said(&lab, "yes", "Yeah, go ahead").await;
    lab.next_turn("turn-yes").await;
    let receipt = lab
        .agent(
            "b1",
            bind(
                request.id,
                request.revision,
                answer(ApprovalDecision::Approve, 'a'),
                message,
            ),
        )
        .await
        .unwrap();
    assert!(receipt.applied);
    // What the host broker reads: this post's request, this action, answered.
    let recorded: (String, String) = sqlx::query_as(
        "SELECT q.state,json_extract(a.value,'$.decision') FROM conversation_posts p
         JOIN ledger_request_sources s ON s.source_kind='post' AND s.source_id=p.id
         JOIN ledger_requests q ON q.id=s.request_id AND q.revision=s.request_revision
         JOIN ledger_responses a ON a.id=q.answer_response_id AND a.actor='owner' AND a.validation='accepted'
         WHERE p.request_key='owner-review-1' AND q.action_digest=? AND a.source_message_id=?",
    )
    .bind("a".repeat(64))
    .bind(message.to_string())
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    assert_eq!(recorded, ("satisfied".into(), "approve".into()));
    // No other request can have this post as its source.
    let sibling = lab
        .open(
            "a2",
            RequestOpen {
                question: request.question.clone(),
                ..approval("sibling", None, 'a')
            },
        )
        .await;
    let attach = LedgerCommand::RequestAttachSource(RequestAttachSource {
        request_id: sibling.id,
        expected_request_revision: sibling.revision,
        source: RequestSourceRef {
            kind: RequestSourceKind::Post,
            id: first.post.id,
        },
        task_id: None,
    });
    assert_eq!(
        lab.agent("a3", attach).await,
        refused("ledger_question_source_reserved")
    );
    // A later no is kept next to the yes, and the broker looks for it.
    let no = said(&lab, "no", "Stop, better not").await;
    lab.next_turn("turn-no").await;
    let withdrawn = lab
        .agent(
            "b2",
            bind(
                request.id,
                request.revision,
                answer(ApprovalDecision::Decline, 'a'),
                no,
            ),
        )
        .await
        .unwrap();
    assert!(!withdrawn.applied);
    let later: String = sqlx::query_scalar(
        "SELECT json_extract(value,'$.decision') FROM ledger_responses WHERE request_id=? AND actor='owner' AND source_message_id=?",
    )
    .bind(request.id.to_string())
    .bind(no.to_string())
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    assert_eq!(later, "decline");
    // An unused yes can also be cancelled.
    let cancel = |id, revision| {
        LedgerCommand::RequestCancel(RequestCancel {
            reason: None,
            request_id: id,
            expected_request_revision: Some(revision),
        })
    };
    let receipt = lab
        .agent("c1", cancel(request.id, request.revision))
        .await
        .unwrap();
    assert!(receipt.applied);
    assert_eq!(receipt.request.unwrap().state, RequestState::Cancelled);
    lab.finish().await;
}
