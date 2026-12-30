//! A message that joined a task is answered there, or by a turn of its own.
use super::super::{hand_back_unanswered, unanswered};
use super::waiting_tests::*;
use super::*;
use crate::production_runtime::{observation_tests::input as event, tests::Case};
use orkestr_v2_contracts::{ExecutionAcceptanceRequest, Receipt};

/// The owner's message went into the turn, which read it.
async fn joined(head: Head) -> (Case, CodexSteeringAuthority, Receipt) {
    joined_while(head, false).await
}

/// The turn may be `writing` a text at that moment.
async fn joined_while(head: Head, writing: bool) -> (Case, CodexSteeringAuthority, Receipt) {
    let (f, a) = working_on(head).await;
    let message = says(&f, "added", "What is the state?").await;
    let mut delivery = next(&f, &a).await.unwrap();
    write(&f, &mut delivery);
    delivery.taken_while_writing(writing);
    f.handle
        .acknowledge_codex_steering(*delivery, 1, true)
        .await
        .unwrap();
    // The turn writes its next text later than that.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    (f, a, message)
}

/// The turn writes `texts` one after the other.
async fn writes(f: &Case, a: &CodexSteeringAuthority, texts: &[&str]) {
    writes_from(f, a, 0, texts).await;
}

/// The same after `before` texts.
async fn writes_from(f: &Case, a: &CodexSteeringAuthority, before: usize, texts: &[&str]) {
    for (at, text) in texts.iter().enumerate() {
        let progress = ProviderEvent::Progress((*text).into());
        f.handle
            .append_provider_event(
                &f.owner,
                &a.provider,
                &event(&a.provider, 2 + (before + at) as u64, progress),
            )
            .await
            .unwrap();
    }
}

/// The turn writes `texts`, the last one is its final answer.
pub(super) async fn ends(f: &Case, a: &CodexSteeringAuthority, texts: &[&str]) {
    ends_from(f, a, 0, texts).await;
}

async fn ends_from(f: &Case, a: &CodexSteeringAuthority, before: usize, texts: &[&str]) {
    writes_from(f, a, before, texts).await;
    let done = f
        .handle
        .append_provider_event(
            &f.owner,
            &a.provider,
            &event(
                &a.provider,
                2 + (before + texts.len()) as u64,
                ProviderEvent::CompletedProposal { synthetic: false },
            ),
        )
        .await
        .unwrap();
    let status = f
        .store
        .execution_status(&f.owner, &f.conversation)
        .await
        .unwrap()
        .unwrap();
    f.store
        .accept_execution(
            &f.owner,
            &f.conversation,
            &ExecutionAcceptanceRequest {
                run_id: a.provider.run.run_id.clone(),
                completion_event_id: done.event_id,
                expected_revision: status.revision,
                request_key: "accept".into(),
            },
        )
        .await
        .unwrap();
}

pub(super) fn told(text: &str) -> String {
    format!(
        "{}{text}",
        crate::production_runtime::steering::unanswered::ASYNC_QUESTION_PREFIX
    )
}

pub(super) async fn waits(f: &Case, message: &Receipt) -> bool {
    let (state, run) = inbox(f, message).await;
    assert_eq!(state == "queued", run.is_none());
    state == "queued"
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_end_gives_the_message_a_turn_of_its_own() {
    for head in [Head::Owner, Head::Timer, Head::Agent] {
        for answer in [
            "NO_REPLY",
            " NO_REPLY\n",
            orkestr_v2_contracts::NO_TEXT_NOTICE,
            "",
        ] {
            let (f, a, message) = joined(head).await;
            let texts: &[&str] = if answer.is_empty() { &[] } else { &[answer] };
            ends(&f, &a, texts).await;
            assert!(waits(&f, &message).await, "{head:?} {answer:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_answered_during_the_task_is_settled() {
    for head in [Head::Owner, Head::Timer, Head::Agent] {
        let (f, a, message) = joined(head).await;
        ends(&f, &a, &[&told("All is well."), "NO_REPLY"]).await;
        assert!(!waits(&f, &message).await, "{head:?}");
    }
}

/// What the turn was writing when it got the message answers nothing, neither
/// at once nor as its final answer. What it begins afterwards does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_already_begun_is_no_answer() {
    let (begun, later) = (told("The copy is done."), told("All is well."));
    for head in [Head::Owner, Head::Timer] {
        for (texts, back) in [
            (&[begun.as_str(), "NO_REPLY"][..], true),
            (&["The copy is done."][..], true),
            (&["The copy is done.", "NO_REPLY"][..], true),
            (&[begun.as_str(), later.as_str(), "NO_REPLY"][..], false),
            (&["The copy is done.", "All is well."][..], false),
        ] {
            let (f, a, message) = joined_while(head, true).await;
            ends(&f, &a, texts).await;
            assert_eq!(waits(&f, &message).await, back, "{head:?} {texts:?}");
        }
    }
}

/// The end of a turn repeats what it wrote before: that is as old as it was.
/// The texts are those `TurnText::finish` composes (`codex_output.rs`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_that_repeats_an_old_text_is_no_answer() {
    use orkestr_v2_contracts::{NO_FINAL_NOTE, OPEN_QUESTIONS_HEADING};
    let asked = format!("{OPEN_QUESTIONS_HEADING}\n1. Which one?");
    let question = told("Which one?");
    let statement = told("The copy runs.");
    let (silent, with_question, last) = (
        format!("NO_REPLY\n\n{asked}"),
        format!("The copy is done.\n\n{asked}"),
        format!("{NO_FINAL_NOTE}\n\nCopying."),
    );
    for head in [Head::Owner, Head::Timer] {
        for (before, writing, after, back) in [
            (
                &[question.as_str()][..],
                false,
                &[silent.as_str()][..],
                true,
            ),
            (
                &[statement.as_str()][..],
                false,
                &["The copy runs."][..],
                true,
            ),
            (&["Copying."][..], false, &[last.as_str()][..], true),
            (&[question.as_str()][..], false, &[asked.as_str()][..], true),
            (
                &[question.as_str()][..],
                true,
                &["The copy is done.", with_question.as_str()][..],
                true,
            ),
            // The same ends, with words the turn began afterwards.
            (
                &[question.as_str()][..],
                false,
                &["The copy is done.", with_question.as_str()][..],
                false,
            ),
            (
                &[statement.as_str()][..],
                false,
                &["Copying.", last.as_str()][..],
                false,
            ),
        ] {
            let (f, a) = working_on(head).await;
            let message = says(&f, "added", "What is the state?").await;
            writes(&f, &a, before).await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let mut delivery = next(&f, &a).await.unwrap();
            write(&f, &mut delivery);
            delivery.taken_while_writing(writing);
            f.handle
                .acknowledge_codex_steering(*delivery, 1, true)
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            ends_from(&f, &a, before.len(), after).await;
            assert_eq!(
                waits(&f, &message).await,
                back,
                "{head:?} {before:?} {after:?}"
            );
        }
    }
}

/// The recovery follows the message until the turn that took it in has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_recovery_knows_whether_the_task_still_works() {
    let (f, a, message) = joined(Head::Timer).await;
    let (owner, conversation) = (f.owner.to_string(), f.conversation.to_string());
    let evidence = async || {
        f.store
            .whatsapp_recovery_evidence(
                &f.token,
                (&owner, &conversation),
                "binding",
                &message.message_id.to_string(),
            )
            .await
            .unwrap()
    };
    let working = evidence().await;
    assert!(working.joined && working.joined_live);
    assert_eq!(working.joined_run, Some(a.provider.run.run_id.to_string()));
    // Core was replaced: the message comes back when the window ends.
    sql(&f, "UPDATE production_runs SET state='blocked'", &[]).await;
    assert!(evidence().await.joined_live);
    sql(&f, "UPDATE execution_windows SET state='closed'", &[]).await;
    assert!(!evidence().await.joined_live);
    sql(&f, "UPDATE execution_windows SET state='active'", &[]).await;
    sql(&f, "UPDATE production_runs SET state='running'", &[]).await;
    ends(&f, &a, &["NO_REPLY"]).await;
    let back = evidence().await;
    assert!(!back.joined && !back.joined_live && back.joined_run.is_none());

    let (f, a, message) = joined(Head::Timer).await;
    let (owner, conversation) = (f.owner.to_string(), f.conversation.to_string());
    ends(&f, &a, &["All is well."]).await;
    let answered = f
        .store
        .whatsapp_recovery_evidence(
            &f.token,
            (&owner, &conversation),
            "binding",
            &message.message_id.to_string(),
        )
        .await
        .unwrap();
    assert!(answered.joined && !answered.joined_live);
}

/// The final answer settles it only where the chat gets that answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_final_answer_counts_where_the_chat_gets_it() {
    for (head, settled) in [
        (Head::Owner, true),
        (Head::Timer, true),
        // No record of the note tool or the host tool broker: not for the chat.
        (Head::Agent, false),
    ] {
        let (f, a, message) = joined(head).await;
        ends(&f, &a, &["All is well."]).await;
        assert_eq!(!waits(&f, &message).await, settled, "{head:?}");
    }
}

/// The task was refused something only the owner's own turn may do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_the_task_may_not_carry_out_gets_its_own_turn() {
    let told = told("I am not allowed to.");
    for texts in [
        &[told.as_str(), "NO_REPLY"][..],
        &["I am not allowed to."][..],
    ] {
        let (f, a, message) = joined(Head::Timer).await;
        sql(&f, "INSERT INTO thread_ask_audit(owner_id,source_conversation_id,source_run_id,grant_generation,target_conversation_id,request_key,text_digest,outcome,at_ms)
             SELECT owner_id,conversation_id,id,1,conversation_id,'ask','0000000000000000000000000000000000000000000000000000000000000000','thread_ask_not_owner_commanded',9000000000000 FROM production_runs WHERE id=?",
        &[&a.provider.run.run_id.to_string()]).await;
        ends(&f, &a, texts).await;
        assert!(waits(&f, &message).await, "{texts:?}");
    }
}

/// The owner's own request is told or continued under its first message;
/// nobody does that for a message in another task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_task_leaves_no_message_behind() {
    for (head, answered, back) in [
        (Head::Owner, false, false),
        (Head::Timer, false, true),
        (Head::Timer, true, false),
        (Head::Agent, false, true),
    ] {
        let (f, a, message) = joined(head).await;
        let text = told("All is well.");
        let texts: &[&str] = if answered { &[&text] } else { &[] };
        writes(&f, &a, texts).await;
        f.handle
            .append_provider_event(
                &f.owner,
                &a.provider,
                &event(&a.provider, 2 + texts.len() as u64, ProviderEvent::Failed),
            )
            .await
            .unwrap();
        assert_eq!(waits(&f, &message).await, back, "{head:?} {answered}");
    }
}

/// Core died with the turn: the end of the window is the last chance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_the_window_leaves_no_message_behind() {
    for (head, back) in [(Head::Owner, false), (Head::Timer, true)] {
        let (f, _a, message) = joined(head).await;
        let window = Uuid::new_v4();
        let mut tx = f.store.begin_writer().await.unwrap();
        for statement in [
            "PRAGMA defer_foreign_keys=ON",
            "UPDATE execution_windows SET id=?",
            "UPDATE execution_window_inputs SET window_id=?",
        ] {
            let query = sqlx::query(statement);
            let query = if statement.contains('?') {
                query.bind(window.to_string())
            } else {
                query
            };
            query.execute(&mut *tx).await.unwrap();
        }
        let events = hand_back_unwritten(&mut tx, &window).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(events.len(), usize::from(back), "{head:?}");
        assert_eq!(waits(&f, &message).await, back, "{head:?}");
    }
}

/// It is handed back once, is not offered to a running turn again, and its own
/// turn is told that it was read before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_handed_back_waits_for_its_own_turn() {
    let (f, a, message) = joined(Head::Agent).await;
    let run = a.provider.run.run_id.to_string();
    let mut tx = f.store.begin_writer().await.unwrap();
    assert!(unanswered::note(&mut tx, &run).await.unwrap().is_none());
    let back = hand_back_unanswered(&mut tx, &run, None).await.unwrap();
    assert_eq!(back, [message.event_id.to_string()]);
    let again = hand_back_unanswered(&mut tx, &run, None).await.unwrap();
    assert!(again.is_empty());
    tx.commit().await.unwrap();
    assert!(waits(&f, &message).await);
    assert!(next(&f, &a).await.is_none());
}
