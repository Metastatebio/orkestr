//! `request.bind_message` for a choice or information question: the owner's
//! answer counts in any wording, as an approval does
//! (`tests_bind_approval.rs`), but only in the chat that asked.
use super::bind::names_request;
use super::binding_text::owner_words;
use super::tests_bind_approval::{a_moment, native, refused, said, shown, OWNER};
use super::tests_binding::choice;
use super::tests_fixture::*;
use super::tests_request_sources::publish;
use super::*;
use orkestr_v2_contracts::InputAuthor;

fn pick(option: &str) -> ResponseValue {
    ResponseValue::Choice {
        option: option.into(),
        note: Some("the agent's reading".into()),
    }
}

/// Asked in the chat with a recommendation, as the agents ask today.
async fn asked(lab: &Lab, key: &str, draft: RequestOpen) -> RequestRef {
    let receipt = lab.agent(key, publish(draft)).await.unwrap();
    receipt.request.unwrap()
}

fn recommended(key: &str, task: Option<LedgerTaskId>) -> RequestOpen {
    RequestOpen {
        recommended: Some("b".into()),
        ..choice(key, task)
    }
}

async fn open_requests(lab: &Lab) -> i64 {
    lab.count("SELECT count(*) FROM ledger_requests WHERE state='open'")
        .await
}

#[tokio::test]
async fn a_go_after_a_recommendation_settles_a_choice_asked_in_the_chat() {
    let mut lab = Lab::new().await;
    let task = lab.task("study").await;
    let request = asked(&lab, "ask", recommended("focus", Some(task))).await;
    shown(&mut lab, "seen").await;
    let words = "[WhatsApp: Owner]\n\nOwner: Go";
    let go = said(&lab, "go", words).await;
    // Core's own reader leaves these words to the agent and asks nothing.
    super::tests_binding::pass(lab.store()).await;
    assert_eq!(open_requests(&lab).await, 1);
    lab.next_turn("turn-go").await;
    let bound = lab.agent("b1", bind(request.id, 1, pick("b"), go)).await;
    let bound = bound.unwrap();
    assert!(bound.applied);
    let continuation = bound.continuation.unwrap();
    assert_eq!(
        (continuation.state, continuation.message_id),
        (ContinuationState::Carried, Some(go))
    );
    let detail = lab.detail(task).await;
    assert_eq!(detail.requests[0].state, RequestState::Satisfied);
    let response = &detail.responses[0];
    assert_eq!(
        (response.actor, response.channel, response.binding),
        (
            LedgerActor::Owner,
            LedgerChannel::Whatsapp,
            Some(MessageBinding::AgentProposed)
        )
    );
    assert_eq!(response.source_message_id, Some(go));
    // The option the agent named, with the owner's words, not the agent's.
    assert_eq!(
        response.value,
        ResponseValue::Choice {
            option: "b".into(),
            note: Some("Go".into())
        }
    );
    lab.finish().await;
}

#[tokio::test]
async fn an_answer_that_nobody_recorded_in_time_still_counts() {
    let mut lab = Lab::new().await;
    let request = asked(&lab, "ask", ask("address", None)).await;
    shown(&mut lab, "seen").await;
    let answer = said(&lab, "answer", "  Main street 1  ").await;
    shown(&mut lab, "later").await;
    let command = bind(request.id, 1, text("Another street"), answer);
    let bound = lab.agent("b1", command).await.unwrap();
    assert!(bound.applied);
    // The running turn carries on; the owner's own words are the answer.
    assert_eq!(bound.continuation.unwrap().message_id, Some(lab.input));
    let value: String = sqlx::query_scalar("SELECT value FROM ledger_responses")
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<ResponseValue>(&value).unwrap(),
        text("Main street 1")
    );
    lab.finish().await;
}

#[tokio::test]
async fn with_several_open_questions_a_go_answers_only_the_last_one() {
    let mut lab = Lab::new().await;
    let first = asked(&lab, "ask-1", recommended("focus", None)).await;
    let second = asked(&lab, "ask-2", recommended("format", None)).await;
    // Core's own question is not one that the chat asked.
    let own = lab.open("ask-3", ask("limit", None)).await;
    sqlx::query("UPDATE ledger_requests SET request_key='system-hop:synthetic' WHERE id=?")
        .bind(own.id.to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
    shown(&mut lab, "seen").await;
    let go = said(&lab, "go", "Go").await;
    let mut covering = bind(first.id, 1, pick("b"), go);
    if let LedgerCommand::RequestBindMessage(bind) = &mut covering {
        bind.covers_several = true;
    }
    for (key, command) in [("b1", bind(first.id, 1, pick("b"), go)), ("b2", covering)] {
        assert_eq!(
            lab.agent(key, command).await,
            refused("ledger_binding_ambiguous"),
            "{key}"
        );
    }
    a_moment().await;
    let bound = lab.agent("b3", bind(second.id, 1, pick("b"), go)).await;
    assert!(bound.unwrap().applied);
    // Closing the later question does not turn the old words to the first.
    assert_eq!(
        lab.agent("b4", bind(first.id, 1, pick("b"), go)).await,
        refused("ledger_binding_ambiguous")
    );
    // A message after that finds one question.
    a_moment().await;
    let next = said(&lab, "next", "OK, go ahead please").await;
    let bound = lab.agent("b5", bind(first.id, 1, pick("b"), next)).await;
    assert!(bound.unwrap().applied);
    lab.finish().await;
}

#[tokio::test]
async fn an_older_question_is_answered_by_its_number_or_its_quote() {
    for (words, quote) in [
        ("R-1 go", None),
        ("1 go", None),
        ("Go", Some("R-1: Which value for focus?")),
        ("Go", Some("Which value for focus?")),
    ] {
        let mut lab = Lab::new().await;
        let first = asked(&lab, "ask-1", recommended("focus", None)).await;
        let second = asked(&lab, "ask-2", recommended("format", None)).await;
        shown(&mut lab, "seen").await;
        let message = match quote {
            Some(quote) => {
                let message = super::tests_binding::quoting(&lab, "m", words, quote, true).await;
                native(&lab, message).await;
                // As Core's intake stores the quote of one of its messages.
                sqlx::query("UPDATE message_reply_to SET reply_to=json_remove(reply_to,'$.message_id') WHERE message_id=?")
                    .bind(message.to_string()).execute(&lab.store().pool).await.unwrap();
                message
            }
            None => said(&lab, "m", words).await,
        };
        assert_eq!(
            lab.agent("b1", bind(second.id, 1, pick("b"), message))
                .await,
            refused("ledger_binding_ambiguous"),
            "{words} {quote:?}"
        );
        let bound = lab.agent("b2", bind(first.id, 1, pick("b"), message)).await;
        assert!(bound.unwrap().applied, "{words} {quote:?}");
        lab.finish().await;
    }
}

#[tokio::test]
async fn an_answer_with_content_counts_for_an_older_question_too() {
    let mut lab = Lab::new().await;
    let street = asked(&lab, "ask-1", ask("address", None)).await;
    let focus = asked(&lab, "ask-2", recommended("focus", None)).await;
    let format = asked(&lab, "ask-3", choice("format", None)).await;
    shown(&mut lab, "seen").await;
    let both = said(&lab, "both", "Main street 1, and go with b").await;
    for (key, request, value) in [
        ("b1", &street, text("the agent's reading")),
        ("b2", &focus, pick("b")),
    ] {
        let mut command = bind(request.id, 1, value, both);
        if let LedgerCommand::RequestBindMessage(bind) = &mut command {
            bind.covers_several = true;
        }
        assert!(lab.agent(key, command).await.unwrap().applied, "{key}");
    }
    let last = asked(&lab, "ask-4", ask("day", None)).await;
    a_moment().await;
    shown(&mut lab, "again").await;
    let label = said(&lab, "label", "Benchmark").await;
    let bound = lab.agent("b3", bind(format.id, 1, pick("a"), label)).await;
    assert!(bound.unwrap().applied);
    assert_eq!(open_requests(&lab).await, 1);
    let day = said(&lab, "day", "1 day").await;
    let bound = lab.agent("b4", bind(last.id, 1, text("1 day"), day)).await;
    assert!(
        bound.unwrap().applied,
        "a number in an answer is no reference"
    );
    lab.finish().await;
}

#[tokio::test]
async fn an_option_said_in_any_sentence_is_the_answer() {
    let stop = RequestOpen {
        options: vec![
            RequestOption {
                key: "wait".into(),
                label: "Keep waiting".into(),
            },
            RequestOption {
                key: "stop".into(),
                label: "Stop".into(),
            },
        ],
        recommended: Some("stop".into()),
        ..choice("search", None)
    };
    for (draft, words, option) in [
        (stop.clone(), "No, stop.", "stop"),
        (stop.clone(), "No, don't keep waiting, stop", "stop"),
        (recommended("focus", None), "No, take b", "b"),
        (recommended("focus", None), "Can you take b?", "b"),
        (recommended("focus", None), "R-1@1 choose: b", "b"),
    ] {
        let mut lab = Lab::new().await;
        let request = asked(&lab, "ask", draft).await;
        shown(&mut lab, "seen").await;
        let message = said(&lab, "m", words).await;
        let bound = lab
            .agent("b1", bind(request.id, 1, pick(option), message))
            .await;
        assert!(bound.unwrap().applied, "{words}");
        lab.finish().await;
    }
    let mut lab = Lab::new().await;
    let request = asked(&lab, "ask", stop).await;
    shown(&mut lab, "seen").await;
    for (n, words) in [
        "No, that is a bad idea",
        "Stop or keep waiting?",
        "R-1@1 choose: wait",
    ]
    .into_iter()
    .enumerate()
    {
        let message = said(&lab, &format!("m{n}"), words).await;
        assert_eq!(
            lab.agent(&format!("b{n}"), bind(request.id, 1, pick("stop"), message))
                .await,
            refused("ledger_binding_unsupported"),
            "{words}"
        );
    }
    lab.finish().await;
}

#[tokio::test]
async fn what_is_not_the_owners_answer_settles_no_choice() {
    let mut lab = Lab::new().await;
    let early = said(&lab, "early", "Go").await;
    a_moment().await;
    let request = asked(&lab, "ask", recommended("focus", None)).await;
    let answer = |option, message| bind(request.id, 1, pick(option), message);
    assert_eq!(
        lab.agent("b-early", answer("b", early)).await,
        refused("ledger_source_too_old")
    );
    shown(&mut lab, "seen").await;
    for (key, author) in [
        ("member", Some(InputAuthor::Member)),
        ("relay", Some(InputAuthor::V1Agent)),
        ("unknown", None),
        // A connector with its own service session.
        ("connector", OWNER),
    ] {
        let message = lab.message(key, "Go", author).await;
        assert_eq!(
            lab.agent(&format!("b-{key}"), answer("b", message)).await,
            refused("ledger_source_not_owner"),
            "{key}"
        );
    }
    let other = lab.case.conversation("Other").await;
    let there = lab.case.message(&other, "there", "Go", OWNER, true).await;
    native(&lab, there).await;
    assert_eq!(
        lab.agent("b-there", answer("b", there)).await,
        refused("ledger_source_unknown")
    );
    for (n, (words, option)) in [
        ("What would you do then?", "b"),
        ("Robustness, please", "a"),
        ("No, leave it.", "b"),
        ("nein danke", "b"),
    ]
    .into_iter()
    .enumerate()
    {
        let message = said(&lab, &format!("w{n}"), words).await;
        assert_eq!(
            lab.agent(&format!("b{n}"), answer(option, message)).await,
            refused("ledger_binding_unsupported"),
            "{words}"
        );
    }
    assert_eq!(lab.count("SELECT count(*) FROM ledger_responses").await, 0);
    assert_eq!(open_requests(&lab).await, 1);
    // A "no" to the recommendation can choose the other option.
    let no = said(&lab, "no", "No, the other one. Can you start today?").await;
    let bound = lab.agent("b-no", answer("a", no)).await.unwrap();
    assert!(bound.applied);
    lab.finish().await;
}

#[test]
fn owner_words_are_cut_to_the_limit() {
    assert_eq!(owner_words("  thanks \n", None), Some("thanks".into()));
    assert_eq!(owner_words("   ", None), None);
    let long = "\u{e9}".repeat(LEDGER_TEXT_MAX);
    let cut = owner_words(&long, None).unwrap();
    assert!(cut.len() <= LEDGER_TEXT_MAX && cut.chars().all(|c| c == '\u{e9}'));
}

#[test]
fn request_references_match_whole_words_only() {
    assert!(names_request("R-12 approved", "R-12"));
    assert!(names_request("ok (r-12).", "R-12"));
    assert!(!names_request("R-123 approved", "R-12"));
    assert!(!names_request("xR-12 approved", "R-12"));
    assert!(!names_request("R-1-2", "R-12"));
    assert!(!names_request("approved", "R-12"));
}
