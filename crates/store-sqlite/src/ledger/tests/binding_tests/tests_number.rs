//! A question is shown once in the chat's footer, and the owner answers it by
//! starting his message with its plain number.
use super::{
    tests_bind_approval::{said, sent},
    tests_binding::{choice, link, pass},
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
