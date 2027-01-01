//! A question is shown once in the chat's footer, and the owner answers it by
//! starting his message with its plain number.
use super::{
    tests_bind_approval::{native, said, sent},
    tests_binding::{choice, link, pass, quoting},
    tests_fixture::*,
    *,
};

async fn footer(lab: &Lab) -> Option<String> {
    lab.store()
        .ledger_whatsapp_footer(lab.case.token(), lab.case.owner(), &lab.c, "Done.")
        .await
        .unwrap()
        .map(|footer| footer.text)
}

/// The chat's answer with its footer, as Core hands it to WhatsApp.
async fn answers(lab: &Lab) -> Option<String> {
    // A send knows whole seconds only.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let footer = footer(lab).await;
    if let Some(footer) = &footer {
        sent(lab, &lab.c, &format!("Done.\n\n{footer}"), None).await;
    }
    footer
}

/// An open request with the number 137.
async fn numbered(lab: &Lab, draft: RequestOpen) -> RequestRef {
    let request = lab.open("open-137", draft).await;
    sqlx::query("UPDATE ledger_requests SET number=137 WHERE id=?")
        .bind(request.id.to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
    request
}

/// WhatsApp took the chat's answer with the footer.
async fn arrived(lab: &Lab) {
    let footer = footer(lab).await.unwrap();
    sent(lab, &lab.c, &footer, Some(super::tests_fixture::lab_now())).await;
}

async fn outcome(lab: &Lab) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT q.state,r.value FROM ledger_requests q LEFT JOIN ledger_responses r ON r.id=q.answer_response_id WHERE q.number=137",
    )
    .fetch_one(&lab.store().pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_question_is_shown_once_for_each_of_its_texts() {
    let lab = Lab::new().await;
    let mut draft = ask("venue", None);
    draft.question = format!("Did you already book {}?", "the long room ".repeat(25));
    let request = lab.open("venue", draft.clone()).await;
    let first = answers(&lab).await.unwrap();
    let line = first.lines().nth(2).unwrap();
    assert!(first.starts_with(
        "\u{2014}\n*Needs you here (1)*\n1 \u{b7} Did you already book the long room"
    ));
    assert!(
        line.chars().count() > 290 && line.ends_with('\u{2026}'),
        "{line}"
    );
    assert!(!first.contains("Reply"));
    for _ in 0..3 {
        assert_eq!(answers(&lab).await, None);
    }
    // A second question is shown alone.
    lab.open("format", choice("format", None)).await;
    assert_eq!(
        answers(&lab).await.unwrap(),
        "\u{2014}\n*Needs you here (1)*\n2 \u{b7} Which value for format? a) Benchmark / b) Robustness"
    );
    // A new text of the first one is a new question.
    draft.question = "Which room did you book?".into();
    let revised = lab.open("venue-again", draft).await;
    assert_eq!((revised.id, revised.revision), (request.id, 2));
    assert_eq!(
        answers(&lab).await.unwrap(),
        "\u{2014}\n*Needs you here (1)*\n1 \u{b7} Which room did you book?"
    );
    assert_eq!(answers(&lab).await, None);
    lab.finish().await;
}

#[tokio::test]
async fn questions_beyond_the_limit_come_with_the_next_message() {
    let lab = Lab::new().await;
    for key in ["one", "two", "three", "four", "five"] {
        lab.open(key, ask(key, None)).await;
    }
    let first = answers(&lab).await.unwrap();
    assert!(
        first.contains("(5)*") && first.contains("\n3 \u{b7} ") && !first.contains("\n4 \u{b7} ")
    );
    let second = answers(&lab).await.unwrap();
    assert!(
        second.contains("(2)*") && second.contains("\n4 \u{b7} ") && second.contains("\n5 \u{b7} ")
    );
    assert_eq!(answers(&lab).await, None);
    lab.finish().await;
}

#[tokio::test]
async fn words_after_the_plain_number_answer_the_question() {
    for (words, text) in [
        (
            "137 - wtf. That's not your goal to track",
            "wtf. That's not your goal to track",
        ),
        ("137- not relevant", "not relevant"),
        ("137: by train", "by train"),
        ("R-137 by train", "by train"),
        ("#137 by train", "by train"),
        ("137-We go by train", "We go by train"),
        ("137 -> by train", "by train"),
        ("137-> 12", "12"),
        ("137 no", "no"),
        (
            "137 - by train\n\nAnd 12 people come",
            "by train\n\nAnd 12 people come",
        ),
    ] {
        for label in ["", "Owner: "] {
            let lab = Lab::new().await;
            numbered(&lab, ask("journey", None)).await;
            let message = said(&lab, "m", &format!("[WhatsApp: Group]\n\n{label}{words}")).await;
            pass(lab.store()).await;
            assert_eq!(
                link(lab.store(), message).await.unwrap().0,
                "explicit_ref",
                "{words}"
            );
            let (state, value) = outcome(&lab).await;
            assert_eq!(state, "satisfied", "{words}");
            let value: ResponseValue = serde_json::from_str(&value.unwrap()).unwrap();
            assert_eq!(value, super::tests_fixture::text(text));
            lab.finish().await;
        }
    }
}

#[tokio::test]
async fn a_refusal_closes_and_only_a_clear_yes_approves() {
    for (draft, words, state) in [
        (approval("send", None, 'a'), "137 - yes", "satisfied"),
        (approval("send", None, 'a'), "137 yes", "satisfied"),
        (approval("send", None, 'a'), "137 - no", "declined"),
        (approval("send", None, 'a'), "137- not relevant", "declined"),
        (approval("send", None, 'a'), "R-137 drop it", "declined"),
        (
            approval("send", None, 'a'),
            "137 - no, drop it.",
            "declined",
        ),
        (
            approval("send", None, 'a'),
            "137 - fine, but not today",
            "open",
        ),
        (approval("send", None, 'a'), "137 - yes?", "open"),
        (approval("send", None, 'a'), "137 - wtf", "open"),
        (approval("send", None, 'a'), "137 people said yes", "open"),
        (choice("format", None), "137 - Benchmark", "satisfied"),
        (choice("format", None), "137 b", "satisfied"),
        (choice("format", None), "137- not relevant", "cancelled"),
        (choice("format", None), "R-137 no", "cancelled"),
        (choice("format", None), "137 - the blue one", "open"),
        (ask("journey", None), "137 - why do you ask?", "open"),
    ] {
        let lab = Lab::new().await;
        numbered(&lab, draft).await;
        arrived(&lab).await;
        said(&lab, "m", &format!("[WhatsApp: Group]\n\n{words}")).await;
        pass(lab.store()).await;
        assert_eq!(outcome(&lab).await.0, state, "{words}");
        lab.finish().await;
    }
}

#[tokio::test]
async fn a_figure_or_a_number_without_an_open_question_is_ordinary_text() {
    let lab = Lab::new().await;
    numbered(&lab, ask("journey", None)).await;
    for (i, words) in [
        "137 people",
        "137 people: all by train",
        "137-page report",
        "137 - 140 people",
        "137-140 people",
        "137:30 minutes",
        "137.5 km",
        "137",
        "About 137 - by train",
        // No such open question.
        "136 yes",
        "136 - yes",
        "#136 no",
    ]
    .into_iter()
    .enumerate()
    {
        let message = said(&lab, &format!("m{i}"), words).await;
        pass(lab.store()).await;
        assert_eq!(
            link(lab.store(), message).await.unwrap(),
            ("none".into(), None, None),
            "{words}"
        );
    }
    assert_eq!(outcome(&lab).await.0, "open");
    // Two questions in one message: the agent reads which is which.
    let second = lab.open("second", ask("second", None)).await;
    let number = second.short_ref.trim_start_matches("R-");
    let both = format!("137 - by train\n{number} - Monday");
    let message = said(&lab, "both", &both).await;
    pass(lab.store()).await;
    assert_eq!(link(lab.store(), message).await.unwrap().0, "ambiguous");
    assert_eq!(outcome(&lab).await.0, "open");
    // Closed meanwhile: a number again.
    said(&lab, "answer", "137 - by train").await;
    pass(lab.store()).await;
    let late = said(&lab, "late", "137 - yes").await;
    pass(lab.store()).await;
    assert_eq!(
        link(lab.store(), late).await.unwrap(),
        ("none".into(), None, None)
    );
    lab.finish().await;
}

#[tokio::test]
async fn a_yes_to_an_approval_that_had_not_arrived_approves_nothing() {
    let lab = Lab::new().await;
    // Core already sends this chat to WhatsApp.
    let earlier = super::tests_fixture::lab_now();
    sent(&lab, &lab.c, "Hello", Some(earlier)).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    numbered(&lab, approval("send", None, 'a')).await;
    let early = said(&lab, "early", "137 - yes").await;
    pass(lab.store()).await;
    assert_eq!(link(lab.store(), early).await.unwrap().0, "ambiguous");
    assert_eq!(outcome(&lab).await.0, "open");
    arrived(&lab).await;
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    said(&lab, "later", "137 - yes").await;
    pass(lab.store()).await;
    assert_eq!(outcome(&lab).await.0, "satisfied");
    lab.finish().await;
}

#[tokio::test]
async fn a_quote_of_something_else_or_the_owners_list_is_left_to_the_agent() {
    let card = "\u{2014}\n*Needs you here (1)*\n137 \u{b7} Which value for journey?";
    for (words, quote, state) in [
        ("137 - by train", Some("R-5: How many days?"), "open"),
        ("137 ok", Some("How many days?"), "open"),
        ("137 - by train", Some(card), "satisfied"),
        ("137: book the train\n138: then the room", None, "open"),
    ] {
        let lab = Lab::new().await;
        numbered(&lab, ask("journey", None)).await;
        match quote {
            Some(quote) => quoting(&lab, "m", words, quote, true).await,
            None => said(&lab, "m", words).await,
        };
        pass(lab.store()).await;
        assert_eq!(outcome(&lab).await.0, state, "{words} {quote:?}");
        lab.finish().await;
    }
}

#[test]
fn a_message_at_the_size_limit_keeps_its_words_without_the_note() {
    let note = vec![("m".to_owned(), "[note]".to_owned())];
    let long = "x".repeat(32_768 - 4);
    assert_eq!(
        super::whatsapp_turn::annotate(&note, "m", long.clone()),
        long
    );
    assert_eq!(
        super::whatsapp_turn::annotate(&note, "m", "x".into()),
        "x\n\n[note]"
    );
}

#[tokio::test]
async fn the_agent_reads_which_question_the_number_means() {
    for (draft, words, note) in [
        (
            ask("journey", None),
            "137- not relevant",
            "[Task ledger: This owner message answered R-137 (\u{201c}Which value for journey?\u{201d}). Use the recorded answer.]",
        ),
        (
            choice("format", None),
            "137 - drop it",
            "[Task ledger: This owner message refused the question R-137 (\u{201c}Which value for format?\u{201d}). It is closed: do not ask it again.]",
        ),
        (
            approval("send", None, 'a'),
            "137 - later maybe",
            "[Task ledger: This owner message is about the open question R-137 (\u{201c}Which value for send?\u{201d}). Nothing is recorded yet: if it answers the question, record it.]",
        ),
    ] {
        let lab = Lab::new().await;
        numbered(&lab, draft).await;
        lab.case.finish_turn(&lab.c, "opening").await;
        let words = format!("[WhatsApp: Group]\n\n{words}");
        said(&lab, "m", &words).await;
        // Before any pass of the binder.
        let text = lab.case.start_turn_text(&lab.c, "answer").await;
        assert_eq!(text, format!("{words}\n\n{note}"));
        lab.finish().await;
    }
    let lab = Lab::new().await;
    numbered(&lab, ask("journey", None)).await;
    lab.case.finish_turn(&lab.c, "opening").await;
    said(&lab, "m", "137 people come").await;
    assert_eq!(
        lab.case.start_turn_text(&lab.c, "figure").await,
        "137 people come"
    );
    lab.finish().await;
}

/// Another chat of the owner, in which a message arrived on WhatsApp.
async fn other_chat(lab: &Lab, text: &str) -> ConversationId {
    let other = lab.case.conversation("Overview").await;
    lab.store()
        .ledger_enroll(lab.case.browser(), lab.case.owner(), &other, true)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    sent(lab, &other, text, Some(super::tests_fixture::lab_now())).await;
    other
}

/// Core's post with the daily list, and its send.
async fn list_chat(lab: &Lab, list: &str) -> ConversationId {
    let other = other_chat(lab, list).await;
    let mut c = lab.store().pool.acquire().await.unwrap();
    let (owner, chat) = (lab.case.owner().to_string(), other.to_string());
    let posted = crate::conversation_posts::insert_core_alert_post(
        &mut c,
        &owner,
        &chat,
        "weekly-overview:needs-you:2027-01-01:1",
        list,
        now_ms(),
    );
    assert!(posted.await.unwrap());
    sqlx::query("UPDATE whatsapp_sends SET source_effect_id='whatsapp-egress:post_weekly_overview:1' WHERE conversation_id=?")
        .bind(other.to_string())
        .execute(&mut *c)
        .await
        .unwrap();
    other
}

/// The note of one owner message in the list chat.
async fn note_there(lab: &Lab, words: &str) -> String {
    let other = list_chat(lab, LIST).await;
    said_in(lab, &other, words).await;
    lab.case.start_turn_text(&other, "there").await
}

async fn said_in(lab: &Lab, chat: &ConversationId, words: &str) -> Uuid {
    let owner = Some(orkestr_v2_contracts::InputAuthor::Owner);
    let message = lab.case.message(chat, "there", words, owner, true).await;
    native(lab, message).await;
    message
}

const LIST: &str = "*Waiting for you*\n137 \u{b7} Chat: Which value?\nList: here";

#[tokio::test]
async fn a_number_from_the_daily_list_answers_the_chat_that_asked() {
    for (draft, words, state, binding) in [
        (
            ask("journey", None),
            "137 - by train",
            "satisfied",
            "explicit_ref",
        ),
        (
            ask("journey", None),
            "R-137 by train",
            "satisfied",
            "explicit_ref",
        ),
        (
            approval("send", None, 'a'),
            "137 yes",
            "satisfied",
            "explicit_ref",
        ),
        (
            approval("send", None, 'a'),
            "137 - not relevant",
            "declined",
            "explicit_ref",
        ),
        (choice("format", None), "137 b", "satisfied", "explicit_ref"),
        (
            choice("format", None),
            "137 - drop it",
            "cancelled",
            "explicit_ref",
        ),
        (
            approval("send", None, 'a'),
            "137 - later maybe",
            "open",
            "ambiguous",
        ),
        (ask("journey", None), "137 people", "open", "none"),
    ] {
        let lab = Lab::new().await;
        numbered(&lab, draft).await;
        let other = list_chat(&lab, LIST).await;
        let message = said_in(&lab, &other, words).await;
        pass(lab.store()).await;
        assert_eq!(
            link(lab.store(), message).await.unwrap().0,
            binding,
            "{words}"
        );
        assert_eq!(outcome(&lab).await.0, state, "{words}");
        // The chat that asked gets the answer as its own input, once.
        let inputs = format!(
            "SELECT count(*) FROM messages m JOIN execution_window_queue q ON q.message_id=m.id AND q.state='queued'
             WHERE m.conversation_id='{}' AND m.text LIKE '[Task ledger] Answer to R-137%'",
            lab.c
        );
        let answered = matches!(state, "satisfied" | "declined");
        assert_eq!(lab.count(&inputs).await, i64::from(answered), "{words}");
        pass(lab.store()).await;
        assert_eq!(lab.count(&inputs).await, i64::from(answered), "{words}");
        lab.finish().await;
    }
}

#[tokio::test]
async fn a_quote_of_the_list_as_whatsapp_shows_it_keeps_the_answer() {
    // The old and the new form; the quote is cut before the question.
    let old = LIST;
    let new = "*Waiting for you*\n\n136 \u{b7} Other: Which day?\n\n137 \u{b7} Chat: Which value?\n\nPut the number in front of your answer.";
    for (list, quote, words, state) in [
        (
            old,
            "helper: *Waiting for you*\n121 \u{b7} Other: Which day\u{2026}",
            "137 - yes",
            "satisfied",
        ),
        (
            new,
            "helper: *Waiting for you*\n\n136 \u{b7} Other: Which\u{2026}",
            "137 - yes",
            "satisfied",
        ),
        (
            new,
            "*Waiting for you*\n\n136 \u{b7} Other: Which\u{2026}",
            "137 yes",
            "satisfied",
        ),
        // Not the title of the list.
        (
            new,
            "helper: Nobody is Waiting for you\n136",
            "137 - yes",
            "open",
        ),
        (
            new,
            "helper: Done.\n*Waiting for you*\n136",
            "137 - yes",
            "open",
        ),
    ] {
        let mut lab = Lab::new().await;
        numbered(&lab, approval("send", None, 'a')).await;
        let other = list_chat(&lab, list).await;
        let asked = std::mem::replace(&mut lab.c, other);
        let message = quoting(&lab, "m", words, quote, true).await;
        native(&lab, message).await;
        pass(lab.store()).await;
        assert_eq!(outcome(&lab).await.0, state, "{quote}");
        lab.c = asked;
        lab.finish().await;
    }
    // The same for a question of the chat in which the list arrives.
    let lab = Lab::new().await;
    numbered(&lab, approval("send", None, 'a')).await;
    arrived(&lab).await;
    let quote = "helper: *Waiting for you*\n\n136 \u{b7} Other: Which\u{2026}";
    let message = quoting(&lab, "m", "137 yes", quote, true).await;
    native(&lab, message).await;
    pass(lab.store()).await;
    assert_eq!(outcome(&lab).await.0, "satisfied");
    lab.finish().await;
}

#[tokio::test]
async fn a_number_answers_another_chat_only_where_its_list_arrived() {
    for (list, text) in [
        ("Hello", "137 - by train"),
        (
            "*Waiting for you*\n136 \u{b7} Chat: Which value?",
            "137 - by train",
        ),
    ] {
        let lab = Lab::new().await;
        numbered(&lab, ask("journey", None)).await;
        let other = list_chat(&lab, list).await;
        let message = said_in(&lab, &other, text).await;
        pass(lab.store()).await;
        assert_eq!(
            link(lab.store(), message).await.unwrap(),
            ("none".into(), None, None),
            "{list}"
        );
        assert_eq!(outcome(&lab).await.0, "open");
        lab.finish().await;
    }
    // A list that an agent wrote with other words approves nothing.
    let lab = Lab::new().await;
    numbered(&lab, approval("send", None, 'a')).await;
    let other = other_chat(&lab, LIST).await;
    let forged = said_in(&lab, &other, "137 yes").await;
    pass(lab.store()).await;
    assert_eq!(
        link(lab.store(), forged).await.unwrap(),
        ("none".into(), None, None)
    );
    assert_eq!(outcome(&lab).await.0, "open");
    lab.finish().await;
    // A text changed after the list is not the one he read.
    let lab = Lab::new().await;
    let mut draft = ask("journey", None);
    numbered(&lab, draft.clone()).await;
    let other = list_chat(&lab, LIST).await;
    draft.question = "Which day?".into();
    assert_eq!(lab.open("again", draft).await.revision, 2);
    said_in(&lab, &other, "137 - by train").await;
    pass(lab.store()).await;
    assert_eq!(outcome(&lab).await.0, "open");
    lab.finish().await;
}

#[tokio::test]
async fn the_agent_of_the_list_chat_leaves_the_work_to_the_chat_that_asked() {
    let lab = Lab::new().await;
    numbered(&lab, ask("journey", None)).await;
    let other = list_chat(&lab, LIST).await;
    said_in(&lab, &other, "137 - by train").await;
    let text = lab.case.start_turn_text(&other, "there").await;
    assert!(text.starts_with("137 - by train\n\n[Task ledger: This owner message answered R-137 (\u{201c}Which value for journey?\u{201d}) of the chat \u{201c}"), "{text}");
    assert!(text.ends_with("do not do its work here.]"), "{text}");
    lab.finish().await;
    // The chat that asked got no input: the note does not say that it goes on.
    for (draft, hold, words, note) in [
        (
            ask("journey", None),
            true,
            "137 - by train",
            "does not go on by itself now.",
        ),
        (
            choice("format", None),
            false,
            "137 - drop it",
            "That chat got no message about it.]",
        ),
    ] {
        let lab = Lab::new().await;
        numbered(&lab, draft).await;
        if hold {
            sqlx::query("UPDATE ledger_requests SET opened_run_id=NULL WHERE number=137")
                .execute(&lab.store().pool)
                .await
                .unwrap();
        }
        let text = note_there(&lab, words).await;
        assert!(text.contains(note), "{text}");
        lab.finish().await;
    }
}

/// Three open questions with the numbers 137 to 139: an approval, a choice and a text.
async fn three(lab: &Lab) {
    numbered(lab, approval("send", None, 'a')).await;
    lab.open("open-138", choice("format", None)).await;
    lab.open("open-139", ask("journey", None)).await;
}

async fn states(lab: &Lab) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM ledger_requests ORDER BY number")
        .fetch_all(&lab.store().pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn every_numbered_line_is_an_answer_of_its_own() {
    let open = ["open"; 3];
    for (words, expected) in [
        (
            "137 - yes\n138 - b\n139 - by train",
            ["satisfied", "satisfied", "satisfied"],
        ),
        ("137 no\n\n138 drop it", ["declined", "cancelled", "open"]),
        ("R-138 a\n#137 - yes", ["satisfied", "satisfied", "open"]),
        // The forms he types.
        (
            "137->yes\n138-b\n139-We go by train",
            ["satisfied", "satisfied", "satisfied"],
        ),
        (
            "139-We got it\n138 -> the blue one\n137 no",
            ["declined", "open", "satisfied"],
        ),
        // A line that is no answer, or has a wrong number, stays alone.
        (
            "139 - by train\n138 - the blue one",
            ["open", "open", "satisfied"],
        ),
        ("137 - yes\n140 - no", ["satisfied", "open", "open"]),
        (
            "23 -> Yes, send it\n137 - yes",
            ["satisfied", "open", "open"],
        ),
        (
            "137 - yes\n138 - which ones?\n139 no",
            ["satisfied", "open", "satisfied"],
        ),
        // A yes waits for the agent if another line can be its condition.
        ("137 - yes\n138 - the blue one", open),
        ("137 - yes\n150 - euros at most", open),
        ("137 - yes\n150: maximum", open),
        (
            "137 - yes\n150 -> at most\n138 b",
            ["open", "satisfied", "open"],
        ),
        ("137 - yes\n#150 at most", open),
        ("137 - yes\n150 - no more than that", open),
        ("137 - yes\n138 euros at most", open),
        ("137 - yes\n138 - b, but R-137 only if it is cheap", open),
        ("137 - yes\n138 - b\nBut both only below 50 euros", open),
        (
            "137 - yes\n138 - which ones?\nBoth only below 50 euros",
            open,
        ),
        ("137 - yes\n23 - yes\nBoth only below 50 euros", open),
        (
            "137 - yes\n139 - by train\nBut both only below 50 euros",
            ["open", "open", "satisfied"],
        ),
        (
            "139 - by train\n\nBoth only below 50 euros\n137 - yes",
            ["open", "open", "satisfied"],
        ),
        (
            "137 - yes\n139 - by train\n12 people at most",
            ["open", "open", "satisfied"],
        ),
        ("137 - yes\n138 - only below 50 euros\nok?", open),
        (
            "137 no\n139 - by train\nwith 12 people",
            ["declined", "open", "satisfied"],
        ),
        ("50 euros at most:\n137 - yes", open),
        ("50 - euros at most\n137 - yes", open),
        // A small letter after the hyphen: a compound.
        (
            "138 - b\n139-page report is attached",
            ["open", "satisfied", "open"],
        ),
        ("139 - by train\n140 no", ["open", "open", "satisfied"]),
        (
            "137 - yes, but is it ready?\n138 - b",
            ["open", "satisfied", "open"],
        ),
        // What may be a condition of the yes above it is not cut off.
        ("137 - yes\n2. Book the room", open),
        ("137 - yes\n2 - only the room", open),
        ("137 - yes\n12 people at most", open),
        (
            "139 - by train\n12 people come",
            ["open", "open", "satisfied"],
        ),
        // Two answers to one question are none.
        ("137 - yes\n137 - no", open),
        (
            "139 - by train\n138 - b\n139 - by bus",
            ["open", "satisfied", "open"],
        ),
        // A number alone on its line.
        ("137\n  138 - b", ["open", "satisfied", "open"]),
        ("137:\n 138: b", ["open", "satisfied", "open"]),
        ("139:\n138: b", ["open", "satisfied", "open"]),
        // His own list.
        ("1. Book the train\n2. Book the room", open),
        ("1 - Book the train\n2 - Book the room", open),
    ] {
        for elsewhere in [false, true] {
            let lab = Lab::new().await;
            three(&lab).await;
            let list = "*Waiting for you*\n137 \u{b7} A: x\n138 \u{b7} B: y\n139 \u{b7} C: z";
            let message = if elsewhere {
                let other = list_chat(&lab, list).await;
                said_in(&lab, &other, words).await
            } else {
                arrived(&lab).await;
                said(&lab, "m", words).await
            };
            pass(lab.store()).await;
            assert_eq!(states(&lab).await, expected, "{words} {elsewhere}");
            let answers = expected
                .iter()
                .filter(|state| matches!(**state, "satisfied" | "declined"));
            let answers = answers.count() as i64;
            assert_eq!(
                super::tests_binding::responses(&lab, message).await,
                answers,
                "{words}"
            );
            lab.finish().await;
        }
    }
}

#[tokio::test]
async fn several_answers_need_questions_that_were_shown_here_before() {
    let lab = Lab::new().await;
    // Core already sends this chat to WhatsApp.
    sent(&lab, &lab.c, "Hello", Some(super::tests_fixture::lab_now())).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    three(&lab).await;
    said(&lab, "early", "138 - b\n139 - by train").await;
    pass(lab.store()).await;
    assert_eq!(states(&lab).await, ["open"; 3]);
    arrived(&lab).await;
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    said(&lab, "later", "138 - b\n139 - by train").await;
    pass(lab.store()).await;
    assert_eq!(states(&lab).await, ["open", "satisfied", "satisfied"]);
    lab.finish().await;
}

#[tokio::test]
async fn the_agent_reads_every_answer_of_the_message() {
    let lab = Lab::new().await;
    three(&lab).await;
    arrived(&lab).await;
    lab.case.finish_turn(&lab.c, "opening").await;
    said(&lab, "m", "137 - yes\n138 - drop it\n139 - by train").await;
    let text = lab.case.start_turn_text(&lab.c, "answer").await;
    assert_eq!(text.matches("[Task ledger: ").count(), 3, "{text}");
    assert!(text.contains("answered R-137 (") && text.contains("answered R-139 ("));
    assert!(text.contains("refused the question R-138 ("));
    lab.finish().await;
}

/// The inputs of the chat that asked, with the key of a question passed back.
async fn passed(lab: &Lab) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT m.text FROM messages m JOIN execution_window_queue q ON q.message_id=m.id AND q.state='queued'
         WHERE m.conversation_id=? AND m.request_key GLOB 'ledger-word:*'",
    )
    .bind(lab.c.to_string())
    .fetch_all(&lab.store().pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_question_back_goes_to_the_chat_that_asked_and_answers_nothing() {
    for draft in [
        approval("send", None, 'a'),
        choice("format", None),
        ask("journey", None),
    ] {
        let lab = Lab::new().await;
        numbered(&lab, draft).await;
        let other = list_chat(&lab, LIST).await;
        let words = "137 -> Yes, but is it ready?\nAnd call the dentist";
        let message = said_in(&lab, &other, words).await;
        pass(lab.store()).await;
        pass(lab.store()).await;
        assert_eq!(outcome(&lab).await, ("open".into(), None));
        assert_eq!(link(lab.store(), message).await.unwrap().0, "ambiguous");
        assert_eq!(
            passed(&lab).await,
            ["[Task ledger] The owner asks about R-137 (revision 1): Yes, but is it ready?\n\n\
              This is no answer: nothing is recorded and the question stays open. Reply to him in this chat."]
        );
        // What he says later still answers it.
        let owner = Some(orkestr_v2_contracts::InputAuthor::Owner);
        let later = lab.case.message(&other, "later", "137 - no", owner, true);
        native(&lab, later.await).await;
        pass(lab.store()).await;
        assert_ne!(outcome(&lab).await.0, "open");
        assert_eq!(passed(&lab).await.len(), 1);
        lab.finish().await;
    }
    // In the chat that asked, its agent reads the message itself.
    let lab = Lab::new().await;
    numbered(&lab, approval("send", None, 'a')).await;
    arrived(&lab).await;
    said(&lab, "m", "137 -> is it ready?").await;
    pass(lab.store()).await;
    assert_eq!(outcome(&lab).await.0, "open");
    assert!(passed(&lab).await.is_empty());
    lab.finish().await;
}

#[tokio::test]
async fn the_agent_of_the_list_chat_reads_what_happened_to_each_line() {
    let lab = Lab::new().await;
    three(&lab).await;
    let list = "*Waiting for you*\n137 \u{b7} A: x\n138 \u{b7} B: y\n139 \u{b7} C: z";
    let other = list_chat(&lab, list).await;
    let words = "139-We got it\n137 -> is it ready?\n23 -> go\n138 -> the blue one";
    said_in(&lab, &other, words).await;
    let text = lab.case.start_turn_text(&other, "there").await;
    let notes: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("[Task ledger"))
        .collect();
    assert_eq!(notes.len(), 3, "{text}");
    assert!(notes[0].contains("answered R-139 ("));
    assert!(
        notes[1].contains("asks about R-137 (") && notes[1].ends_with("do not answer it here.]")
    );
    assert!(notes[2].contains("for the lines that start with 23, 138: "));
    assert_eq!(states(&lab).await, ["open", "open", "satisfied"]);
    lab.finish().await;
}

#[tokio::test]
async fn a_full_queue_stops_no_clear_answer() {
    let lab = Lab::new().await;
    three(&lab).await;
    let list = "*Waiting for you*\n137 \u{b7} A: x\n138 \u{b7} B: y\n139 \u{b7} C: z";
    let other = list_chat(&lab, list).await;
    said_in(&lab, &other, "138 - drop it\n137 -> is it ready?").await;
    let owner = lab.case.owner();
    let rows = orkestr_v2_contracts::MAX_QUEUED_WINDOW_REQUESTS;
    for n in 0..rows {
        let input = orkestr_v2_contracts::MessageInput {
            client_message_id: format!("fill-{n}"),
            text: "x".into(),
        };
        let mut tx = lab.store().pool.begin().await.unwrap();
        let chat = &lab.c;
        let admitted = crate::intake::admit_in_transaction(&mut tx, owner, chat, &input)
            .await
            .unwrap();
        let receipt = &admitted.receipt;
        let queued = crate::source_continuation::enqueue(&mut tx, owner, chat, &input, receipt);
        if queued.await.is_err() {
            break;
        }
        tx.commit().await.unwrap();
    }
    pass(lab.store()).await;
    assert_eq!(states(&lab).await, ["open", "cancelled", "open"]);
    assert!(passed(&lab).await.is_empty());
    lab.finish().await;
}
