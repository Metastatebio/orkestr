//! A message with a file joins the running task like any other.
use super::unanswered_tests::{ends, told, waits};
use super::waiting_tests::*;
use super::*;
use crate::production_runtime::{tests::Case, DEFAULT_DEEP_BURST_QUIET_MS as QUIET_MS};
use orkestr_v2_contracts::Receipt;

const COPY: &str = "[WhatsApp attachments imported into this conversation's attachment store, manifest 00000000-0000-4000-8000-000000000006:\n- photo.jpg (image/jpeg, 9 bytes, reference 00000000-0000-4000-8000-000000000007, local file /srv/copies/photo.jpg)\nOpen the local file to see an attachment (for an image use your image viewing tool).]";

/// The task of `head`, with the quiet window of the server.
async fn working_quietly(head: Head) -> (Case, CodexSteeringAuthority) {
    let (mut f, a) = working_on(head).await;
    f.handle = f.handle.clone().with_deep_burst_quiet_ms(QUIET_MS);
    (f, a)
}

/// The message came `ms` milliseconds ago, and Core admitted it at once.
async fn arrived_ago(f: &Case, message: &Receipt, ms: i64) {
    fetched(f, message, ms, ms).await;
}

/// It came `observed` milliseconds ago and was admitted `ms` ago.
async fn fetched(f: &Case, message: &Receipt, observed: i64, ms: i64) {
    let ago = format!("-{}.{:03} seconds", ms / 1000, ms % 1000);
    sql(
        f,
        "UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now',?1) WHERE id=?2",
        &[&ago, &message.event_id.to_string()],
    )
    .await;
    sql(f, "UPDATE whatsapp_ingress_events SET observed_at_ms=(SELECT printf('%019d',CAST(round(unixepoch(occurred_at,'subsec')*1000) AS INTEGER)-CAST(?1 AS INTEGER)) FROM events WHERE id=?2) WHERE accepted_event_id=?2",
        &[&(observed - ms).to_string(), &message.event_id.to_string()]).await;
}

async fn sends_file(f: &Case, key: &str, caption: &str, ago: i64) -> Receipt {
    let message = says(f, key, &format!("{caption}\n\n{COPY}")).await;
    sql(
        f,
        "UPDATE whatsapp_ingress_events SET expects_media=1 WHERE event_id=?",
        &[key],
    )
    .await;
    arrived_ago(f, &message, ago).await;
    message
}

async fn sends_text(f: &Case, key: &str, text: &str, ago: i64) -> Receipt {
    let message = says(f, key, text).await;
    arrived_ago(f, &message, ago).await;
    message
}

/// The turn takes the next message in; what it is told.
async fn takes(f: &Case, a: &CodexSteeringAuthority) -> Option<String> {
    let mut delivery = next(f, a).await?;
    write(f, &mut delivery);
    let text = delivery.turn_text();
    f.handle
        .acknowledge_codex_steering(*delivery, 1, true)
        .await
        .unwrap();
    Some(text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_joins_with_the_place_of_its_copy() {
    for (head, note) in [(Head::Owner, NOTE), (Head::Timer, NOTE_ELSEWHERE)] {
        let (f, a) = working_quietly(head).await;
        let photo = sends_file(&f, "photo", "What is this?", 0).await;
        // Another one may follow at once.
        assert!(takes(&f, &a).await.is_none(), "{head:?}");
        assert!(waits(&f, &photo).await);
        arrived_ago(&f, &photo, QUIET_MS + 100).await;
        assert_eq!(
            takes(&f, &a).await.unwrap(),
            format!("{note}\n\nWhat is this?\n\n{COPY}")
        );
        assert!(!waits(&f, &photo).await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn photos_sent_together_get_one_answer() {
    for (head, note, more) in [
        (Head::Owner, NOTE, MORE),
        (Head::Timer, NOTE_ELSEWHERE, MORE_ELSEWHERE),
        (Head::Agent, NOTE_ELSEWHERE, MORE_ELSEWHERE),
    ] {
        let (f, a) = working_quietly(head).await;
        let first = sends_file(&f, "one", "", 1_500).await;
        let second = sends_file(&f, "two", "", 100).await;
        // The last one came a moment ago: a third may follow.
        assert!(takes(&f, &a).await.is_none(), "{head:?}");
        // The question about them completes them, so nothing waits longer.
        let question = sends_text(&f, "question", "Which is better?", 0).await;
        for (note, end) in [(more, COPY), (more, COPY), (note, "Which is better?")] {
            let told = takes(&f, &a).await.unwrap();
            assert!(
                told.starts_with(note) && told.ends_with(end),
                "{head:?}: {told}"
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        ends(&f, &a, &[&told("The second one."), "NO_REPLY"]).await;
        for message in [&first, &second, &question] {
            assert!(!waits(&f, message).await, "{head:?}");
        }
    }
}

/// The turn may end before the last part reaches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parts_without_an_answer_wait_again() {
    let (f, a) = working_quietly(Head::Timer).await;
    let first = sends_file(&f, "one", "", QUIET_MS + 1_500).await;
    let second = sends_file(&f, "two", "", QUIET_MS + 100).await;
    assert!(takes(&f, &a).await.unwrap().starts_with(MORE_ELSEWHERE));
    ends(&f, &a, &["NO_REPLY"]).await;
    assert!(waits(&f, &first).await && waits(&f, &second).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_file_makes_messages_one() {
    // Texts alone are neither held up nor put together.
    let (f, a) = working_quietly(Head::Owner).await;
    sends_text(&f, "one", "Use the other file.", 100).await;
    sends_text(&f, "two", "And tell me when.", 0).await;
    for _ in 0..2 {
        assert!(takes(&f, &a).await.unwrap().starts_with(NOTE));
    }
    // Photos far apart are two messages.
    let (f, a) = working_quietly(Head::Owner).await;
    sends_file(&f, "one", "", 4 * QUIET_MS).await;
    sends_file(&f, "two", "", QUIET_MS + 100).await;
    for _ in 0..2 {
        assert!(takes(&f, &a).await.unwrap().starts_with(NOTE));
    }
    // A stream of them holds the first no longer than a burst.
    let (f, a) = working_quietly(Head::Owner).await;
    for n in (0..6).rev() {
        sends_file(&f, &format!("photo-{n}"), "", n * 2_100).await;
    }
    assert!(takes(&f, &a).await.unwrap().starts_with(MORE));
}

/// The next photo is still being fetched when the window has passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_photo_on_its_way_in_is_waited_for() {
    let (f, a) = working_quietly(Head::Owner).await;
    let first = sends_file(&f, "one", "", QUIET_MS + 100).await;
    sql(&f, "INSERT INTO whatsapp_ingress_events(binding_id,event_id,provider_message_id,sequence,kind,sender_id,participant_id,author_role,author_label,from_me,expects_media,accepted_epoch,grant_generation,observed_at_ms,state,metadata_sha256)
             SELECT 'binding','two','two',printf('%019d',CAST(sequence AS INTEGER)+1),'message','sender','participant','owner','Owner',0,1,'0000000000000000001',1,printf('%019d',CAST(strftime('%s','now') AS INTEGER)*1000-2000),'reserved',?1 FROM whatsapp_ingress_events WHERE event_id='one'",
        &[&"0".repeat(64)]).await;
    assert!(takes(&f, &a).await.is_none());
    // Not for ever.
    arrived_ago(&f, &first, 4 * QUIET_MS + 100).await;
    sql(&f, "UPDATE whatsapp_ingress_events SET observed_at_ms=(SELECT printf('%019d',CAST(strftime('%s',occurred_at) AS INTEGER)*1000) FROM events WHERE id=?) WHERE event_id='two'", &[&first.event_id.to_string()]).await;
    assert!(takes(&f, &a).await.unwrap().starts_with(NOTE));
}

/// A photo counts from when it came, not from when Core had fetched it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_photo_that_took_long_to_fetch_is_a_part_too() {
    for (observed, note) in [(6_000, MORE), (2_900, NOTE)] {
        let (f, a) = working_quietly(Head::Owner).await;
        sends_file(&f, "one", "", 7_000).await;
        let second = sends_file(&f, "two", "", 0).await;
        // Four seconds or more after the first.
        fetched(&f, &second, observed, 2_600).await;
        let question = sends_text(&f, "question", "Which is better?", 0).await;
        fetched(&f, &question, 2_600, 2_500).await;
        for note in [note, MORE, NOTE] {
            let told = takes(&f, &a).await.unwrap();
            assert!(told.starts_with(note), "{observed}: {told}");
        }
    }
}

/// Between its admission and its place in the window the next photo counts as
/// on its way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_photo_not_yet_in_the_window_is_waited_for() {
    let (f, a) = working_quietly(Head::Owner).await;
    sends_file(&f, "one", "", QUIET_MS + 1_500).await;
    let second = sends_file(&f, "two", "", QUIET_MS + 100).await;
    let mut conn = f.store.pool.acquire().await.unwrap();
    sqlx::query("DELETE FROM execution_window_inputs WHERE event_id=?")
        .bind(second.event_id.to_string())
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert!(takes(&f, &a).await.is_none());
}

/// A part the turn has no room for is not announced, and the owner's switch
/// for bursts keeps every message on its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_part_that_can_join_is_announced() {
    let (f, a) = working_quietly(Head::Owner).await;
    sends_file(&f, "one", "", QUIET_MS + 1_500).await;
    let long = "x".repeat(DEEP_GROUP_TEXT_BUDGET - COPY.len());
    let text = sends_text(&f, "long", &long, QUIET_MS + 100).await;
    assert!(takes(&f, &a).await.unwrap().starts_with(NOTE));
    assert!(takes(&f, &a).await.is_none());
    assert!(waits(&f, &text).await);

    let (f, a) = working_quietly(Head::Owner).await;
    sql(&f, "INSERT INTO conversation_settings(conversation_id,owner_id,revision,provider,honor_no_reply,provider_generation,updated_at_ms,deep_grouping) VALUES(?,?,1,'codex',1,0,0,0)", &[&f.conversation.to_string(), &f.owner.to_string()]).await;
    sends_file(&f, "one", "", 1_000).await;
    sends_file(&f, "two", "", 0).await;
    for _ in 0..2 {
        assert!(takes(&f, &a).await.unwrap().starts_with(NOTE));
    }
}

/// Core says in the text that a copy is late or that the file is missing. The
/// turn gets those words as they are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_or_lost_file_is_named_to_the_turn() {
    let late = format!(
        "{}\nThe file is still being written. If it is missing, wait a moment and try again.]",
        COPY.strip_suffix(']').unwrap()
    );
    let lost = "[WhatsApp file not received: plan.pdf (application/pdf, 20000000 bytes): it is larger than the 16 MiB limit. You cannot open it; tell the sender.]";
    for note in [late.as_str(), lost] {
        let (f, a) = working_quietly(Head::Timer).await;
        sends_text(&f, "file", &format!("See this.\n\n{note}"), QUIET_MS + 100).await;
        assert_eq!(
            takes(&f, &a).await.unwrap(),
            format!("{NOTE_ELSEWHERE}\n\nSee this.\n\n{note}")
        );
    }
}

/// `stop` with a photo is treated as `stop` alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caption_that_asks_for_a_stop_is_treated_as_the_word_alone() {
    // Core's own first line makes the word ordinary text for the turn.
    for (text, joins) in [("stop", false), ("[WhatsApp: Owner]\n\nstop", true)] {
        for file in [false, true] {
            let (f, a) = working_quietly(Head::Owner).await;
            if file {
                sends_file(&f, "stop", text, QUIET_MS + 100).await;
            } else {
                sends_text(&f, "stop", text, QUIET_MS + 100).await;
            }
            assert_eq!(takes(&f, &a).await.is_some(), joins, "{text}, file {file}");
        }
    }
}
