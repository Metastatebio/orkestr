use super::*;
use orkestr_v2_contracts::ExecutionModelSource;
use serde_json::json;

fn active(model: Option<&str>) -> TurnStream {
    let mut stream = TurnStream::new("thread-owned", 1).unwrap();
    stream
        .receive(
            &json!({"id":1,"result":{"model":model,"turn":{"id":"turn-owned","status":"inProgress"}}})
                .to_string(),
        )
        .unwrap();
    stream.receive(&json!({"method":"turn/started","params":{"threadId":"thread-owned","turn":{"id":"turn-owned","status":"inProgress"}}}).to_string()).unwrap();
    stream
}
fn answer(stream: &mut TurnStream, id: &str) {
    stream.receive(&json!({"method":"item/completed","params":{"threadId":"thread-owned","turnId":"turn-owned",
        "item":{"id":id,"type":"agentMessage","text":"synthetic answer","phase":"commentary"}}}).to_string()).unwrap();
}
#[test]
fn native_default_and_rerouted_answer_are_separate_from_execution_authority() {
    let mut stream = active(Some("native-reported-model"));
    let resolved = stream.take_model_observation().unwrap();
    assert_eq!(resolved.source, ExecutionModelSource::Resolved);
    assert!(stream.take_model_observation().is_none());
    answer(&mut stream, "first");
    assert_eq!(
        stream.take_model_observation().unwrap().model,
        "native-reported-model"
    );
    stream.receive(&json!({"method":"model/rerouted","params":{"threadId":"thread-owned","turnId":"turn-owned","toModel":"native-rerouted-model"}}).to_string()).unwrap();
    assert!(!stream.take_model_attempt_start());
    assert!(stream.take_model_observation().is_none());
    answer(&mut stream, "second");
    let actual = stream.take_model_observation().unwrap();
    assert_eq!(actual.source, ExecutionModelSource::Answer);
    assert_eq!(actual.model, "native-rerouted-model");
    assert!(
        stream.terminal().is_none(),
        "metadata cannot complete a run"
    );
}
#[test]
fn unreported_or_unconfirmed_override_is_not_inferred_as_an_answer() {
    let mut stream = active(None);
    answer(&mut stream, "first");
    assert!(stream.take_model_observation().is_none());
}
#[test]
fn terminal_native_context_attaches_effort_to_the_answer_already_observed() {
    let mut stream = active(Some("native-model"));
    assert_eq!(
        stream.take_model_observation().unwrap().source,
        ExecutionModelSource::Resolved
    );
    answer(&mut stream, "first");
    assert_eq!(
        stream.take_model_observation().unwrap().reasoning_effort,
        None
    );
    stream
        .receive(
            &json!({"method":"turn/completed","params":{"threadId":"thread-owned",
        "turn":{"id":"turn-owned","status":"completed"},"answerModelEvidence":{
            "model":"native-model","reasoningEffort":"high"}}})
            .to_string(),
        )
        .unwrap();
    let actual = stream.take_model_observation().unwrap();
    assert_eq!(actual.source, ExecutionModelSource::Answer);
    assert_eq!(actual.model, "native-model");
    assert_eq!(actual.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn terminal_native_context_can_correct_the_model_and_effort_reported_at_start() {
    let mut stream = TurnStream::new("thread-owned", 1).unwrap();
    stream
        .receive(
            &json!({"id":1,"result":{"model":"native-initial","reasoningEffort":"high",
                "turn":{"id":"turn-owned","status":"inProgress"}}})
            .to_string(),
        )
        .unwrap();
    answer(&mut stream, "first");
    while stream.take_model_observation().is_some() {}
    stream
        .receive(
            &json!({"method":"turn/completed","params":{"threadId":"thread-owned",
                "turn":{"id":"turn-owned","status":"completed"},"answerModelEvidence":{
                    "model":"native-changed","reasoningEffort":"low"}}})
            .to_string(),
        )
        .unwrap();
    let actual = std::iter::from_fn(|| stream.take_model_observation())
        .find(|observation| observation.source == ExecutionModelSource::Answer)
        .unwrap();
    assert_eq!(actual.model, "native-changed");
    assert_eq!(actual.reasoning_effort.as_deref(), Some("low"));
}
fn observed() -> Value {
    json!({"method":"model/observed","params":{"threadId":"thread-owned",
        "requestId":1,"model":"native-confirmed-model","reasoningEffort":"high"}})
}
#[test]
fn late_native_confirmation_identifies_the_answer_already_observed() {
    let mut stream = active(None);
    answer(&mut stream, "first");
    assert!(stream.take_model_observation().is_none());

    stream.receive(&observed().to_string()).unwrap();
    let resolved = stream.take_model_observation().unwrap();
    assert_eq!(resolved.source, ExecutionModelSource::Resolved);
    let actual = stream.take_model_observation().unwrap();
    assert_eq!(actual.source, ExecutionModelSource::Answer);
    assert_eq!(actual.model, "native-confirmed-model");
    assert_eq!(actual.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn broker_confirmed_override_before_ack_reports_answer_only_after_native_text() {
    let mut stream = TurnStream::new("thread-owned", 1).unwrap();
    stream.receive(&observed().to_string()).unwrap();
    let resolved = stream.take_model_observation().unwrap();
    assert_eq!(resolved.source, ExecutionModelSource::Resolved);
    assert_eq!(resolved.model, "native-confirmed-model");
    assert!(stream.next_event().is_none());
    assert!(stream.terminal().is_none());
    assert!(!stream.acknowledged && !stream.started && stream.turn.is_none());
    stream
        .receive(
            &json!({"id":1,"result":{"turn":{"id":"turn-owned","status":"inProgress"}}})
                .to_string(),
        )
        .unwrap();
    answer(&mut stream, "first");
    let actual = stream.take_model_observation().unwrap();
    assert_eq!(actual.source, ExecutionModelSource::Answer);
    assert_eq!(actual.model, "native-confirmed-model");
    assert_eq!(actual.reasoning_effort.as_deref(), Some("high"));
    stream.receive(&observed().to_string()).unwrap();
    assert!(stream.take_model_observation().is_none());
    assert!(stream.terminal().is_none());
}
#[test]
fn acknowledged_native_effort_never_carries_over_to_a_rerouted_answer() {
    let mut stream = TurnStream::new("thread-owned", 1).unwrap();
    stream
        .receive(
            &json!({"id":1,"result":{"model":"native-model","reasoningEffort":"high",
        "turn":{"id":"turn-owned","status":"inProgress"}}})
            .to_string(),
        )
        .unwrap();
    assert_eq!(
        stream.take_model_observation().unwrap().source,
        ExecutionModelSource::Resolved
    );
    answer(&mut stream, "first");
    assert_eq!(
        stream
            .take_model_observation()
            .unwrap()
            .reasoning_effort
            .as_deref(),
        Some("high")
    );
    stream
        .receive(
            &json!({"method":"model/rerouted","params":{"threadId":"thread-owned",
        "turnId":"turn-owned","toModel":"rerouted-model"}})
            .to_string(),
        )
        .unwrap();
    assert!(!stream.take_model_attempt_start());
    assert!(stream.take_model_observation().is_none());
    answer(&mut stream, "second");
    let actual = stream.take_model_observation().unwrap();
    assert_eq!(actual.model, "rerouted-model");
    assert_eq!(actual.reasoning_effort, None);
}
#[test]
fn optional_confirmation_is_ignored_when_foreign_malformed_terminal_or_cancelled() {
    for (key, value) in [
        ("threadId", json!("foreign")),
        ("requestId", json!(2)),
        ("requestId", json!("1")),
        ("model", json!("private\nvalue")),
        ("model", Value::Null),
    ] {
        let mut stream = active(None);
        let mut frame = observed();
        frame["params"][key] = value;
        stream.receive(&frame.to_string()).unwrap();
        assert!(stream.take_model_observation().is_none());
        assert!(stream.terminal().is_none());
        assert!(!stream.poisoned);
        stream.receive(&observed().to_string()).unwrap();
        assert!(stream.take_model_observation().is_some());
    }
    for terminal in [false, true] {
        let mut stream = active(None);
        if terminal {
            stream.terminal = Some(ProviderEvent::Stopped);
        } else {
            stream.interrupt_claimed = true;
        }
        stream.receive(&observed().to_string()).unwrap();
        assert!(stream.take_model_observation().is_none());
    }
}
#[test]
fn settings_and_completion_cannot_overwrite_a_native_reroute() {
    let mut stream = active(Some("native-initial"));
    stream.take_model_observation();
    stream
        .receive(
            &json!({"method":"model/rerouted","params":{"threadId":"thread-owned",
                "turnId":"turn-owned","toModel":"native-rerouted"}})
            .to_string(),
        )
        .unwrap();
    assert_eq!(stream.current_model(), Some("native-rerouted"));
    assert!(stream.take_model_observation().is_none());
    stream.receive(&observed().to_string()).unwrap();
    assert!(stream.take_model_observation().is_none());
    answer(&mut stream, "first");
    let actual = stream.take_model_observation().unwrap();
    assert_eq!(actual.model, "native-rerouted");
    assert_eq!(actual.reasoning_effort, None);
    stream
        .receive(
            &json!({"method":"turn/completed","params":{"threadId":"thread-owned",
                "turn":{"id":"turn-owned","status":"completed"},"answerModelEvidence":{
                    "model":"native-initial","reasoningEffort":"high"}}})
            .to_string(),
        )
        .unwrap();
    assert!(stream.take_model_observation().is_none());
}
#[test]
fn foreign_or_late_reroute_cannot_change_this_run() {
    for (key, value) in [
        ("threadId", "foreign"),
        ("turnId", "foreign"),
        ("toModel", "model\nprivate"),
    ] {
        let mut stream = active(Some("native-reported-model"));
        let mut frame = json!({"method":"model/rerouted","params":{"threadId":"thread-owned","turnId":"turn-owned","toModel":"new-model"}});
        frame["params"][key] = json!(value);
        assert!(stream.receive(&frame.to_string()).is_err());
        assert!(stream.receive(&frame.to_string()).is_err());
    }
}

#[test]
fn rerouted_commentary_does_not_identify_an_earlier_unreported_final_answer() {
    for complete_before_reroute in [true, false] {
        let mut stream = active(None);
        let message = |boundary: &str| {
            json!({"method":boundary,"params":{
            "threadId":"thread-owned","turnId":"turn-owned","item":{"id":"final",
                "type":"agentMessage","text":"final reply","phase":"final_answer"}}})
        };
        let boundary = if complete_before_reroute {
            "item/completed"
        } else {
            "item/started"
        };
        stream.receive(&message(boundary).to_string()).unwrap();
        stream
            .receive(
                &json!({"method":"model/rerouted","params":{"threadId":"thread-owned",
            "turnId":"turn-owned","toModel":"rerouted-model"}})
                .to_string(),
            )
            .unwrap();
        answer(&mut stream, "commentary");
        while stream.next_event().is_some() {}
        if !complete_before_reroute {
            stream
                .receive(&message("item/completed").to_string())
                .unwrap();
        }
        stream
            .receive(
                &json!({"method":"turn/completed","params":{"threadId":"thread-owned",
            "turn":{"id":"turn-owned","status":"completed"}}})
                .to_string(),
            )
            .unwrap();
        let reply = std::iter::from_fn(|| stream.next_event())
            .filter_map(|event| match event {
                ProviderEvent::Progress(text) => Some(text),
                _ => None,
            })
            .last();
        assert_eq!(reply.as_deref(), Some("final reply"));
        assert!(stream.take_model_observation().is_none());
    }
}
