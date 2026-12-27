//! An approval counts in the owner's own words: the agent names the message,
//! the server checks who wrote it, when, and that it does not say otherwise.
use super::tests_binding::{link, pass, quoting, responses};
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
/// session, but an admitted event of the conversation's binding.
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
         SELECT 'binding-'||m.conversation_id,m.id,m.id,printf('%019d',m.sequence),'message','sender','participant','owner','Owner',0,0,printf('%019d',1),1,printf('%019d',1),'admitted',?2,?2,'{}',m.id,e.id
         FROM messages m JOIN events e ON e.message_id=m.id AND e.kind='message_accepted' WHERE m.id=?1")
        .bind(&id).bind("0".repeat(64)).execute(&mut *c).await.unwrap();
    run("PRAGMA foreign_keys=ON")
        .execute(&mut *c)
        .await
        .unwrap();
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
    let message = lab.message("all", words, OWNER).await;
    native(&lab, message).await;
    pass(lab.store()).await;
    assert_eq!(responses(&lab, message).await, 0);
    lab.next_turn("turn-all").await;
    for (request, digest) in &open {
        let receipt = lab
            .agent(&format!("b-{digest}"), yes(request, *digest, message))
            .await
            .unwrap();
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
    let unseen = lab.message("unseen", "yes", OWNER).await;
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
        (
            "ask",
            "What does it cost?",
            OWNER,
            "ledger_binding_unsupported",
        ),
        ("thanks", "Thanks!", OWNER, "ledger_binding_unsupported"),
        ("named", "2 is fine", OWNER, "ledger_binding_ambiguous"),
        ("ref", "R-2 yes", OWNER, "ledger_binding_ambiguous"),
    ] {
        let message = lab.message(key, words, author).await;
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
    assert_eq!(lab.count("SELECT count(*) FROM ledger_responses").await, 0);
    // A bare yes is one answer.
    let bare = lab.message("bare", "ok", OWNER).await;
    assert!(
        lab.agent("b1", yes(&request, 'a', bare))
            .await
            .unwrap()
            .applied
    );
    assert_eq!(
        lab.agent("b2", yes(&other, 'b', bare)).await,
        refused("ledger_binding_ambiguous")
    );
    lab.finish().await;
}

#[tokio::test]
async fn a_revised_request_needs_an_answer_to_its_new_text() {
    let mut lab = Lab::new().await;
    let first = lab.open("a1", approval("send", None, 'a')).await;
    shown(&mut lab, "seen").await;
    let message = lab.message("ok", "Sure, go ahead", OWNER).await;
    let revised = lab.open("a2", approval("send", None, 'b')).await;
    assert_eq!((revised.id, revised.revision), (first.id, 2));
    assert_eq!(
        lab.agent("b1", yes(&revised, 'b', message)).await,
        refused("ledger_source_too_old")
    );
    shown(&mut lab, "again").await;
    let no = lab.message("no", "Lass das lieber", OWNER).await;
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
    assert_eq!(
        lab.agent("b1", yes(&first, 'a', bare)).await,
        refused("ledger_binding_ambiguous")
    );
    let words = "Approve the ones waiting for approval";
    let list = quoting(&lab, "list", words, quote, true).await;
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
    let no = lab
        .message("no", "[WhatsApp: Owner]\n\nOwner: 1 no", OWNER)
        .await;
    native(&lab, no).await;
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
