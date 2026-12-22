use crate::ports::Blocker;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnErrorClass {
    None,
    Capacity,
    Policy,
    ModelUnavailable,
}

/// Read only the broker's closed evidence for a terminal failure.
pub(super) fn error_class(turn: &Value) -> Result<TurnErrorClass, Blocker> {
    use TurnErrorClass as Class;
    match turn.get("error") {
        None | Some(Value::Null) => Ok(Class::None),
        Some(Value::Object(error)) => match error.get("class").and_then(Value::as_str) {
            Some("capacity") if error.len() == 1 => Ok(Class::Capacity),
            Some("policy") if error.len() == 1 => Ok(Class::Policy),
            Some("model_unavailable")
                if error.iter().all(|(key, value)| {
                    key == "class"
                        || (matches!(key.as_str(), "requestedModel" | "reportedModel" | "model")
                            && value
                                .as_str()
                                .is_some_and(orkestr_v2_contracts::valid_observed_model))
                }) =>
            {
                Ok(Class::ModelUnavailable)
            }
            _ => Err(Blocker::Protocol),
        },
        Some(_) => Err(Blocker::Protocol),
    }
}

#[cfg(test)]
mod tests {
    use crate::{codex_rpc::turn::TurnStream, ports::ProviderEvent};
    use orkestr_v2_contracts::ExecutionFailureClass::ModelUnavailable;
    use serde_json::json;

    #[test]
    fn immediate_rejection_uses_reported_model_for_evidence_without_started() {
        let mut turn = TurnStream::new("thread", 1).unwrap();
        turn.receive(
            &json!({"id":1,"error":{"code":0,"message":"Model unavailable",
                "class":"model_unavailable","requestedModel":"gpt-example",
                "reportedModel":"GPT-example"}})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            turn.next_event(),
            Some(ProviderEvent::ModelRejected {
                requested_model: "gpt-example".into()
            })
        );
        let observation = turn.take_model_observation().unwrap();
        assert_eq!(
            observation.source,
            orkestr_v2_contracts::ExecutionModelSource::Refused
        );
        assert_eq!(observation.model, "GPT-example");
        assert!(turn.finish().is_ok());
    }

    #[test]
    fn legacy_rejection_model_is_only_request_identity() {
        let mut turn = TurnStream::new("thread", 1).unwrap();
        turn.receive(
            &json!({"id":1,"error":{"code":0,"message":"Model unavailable",
                "class":"model_unavailable","model":"gpt-example"}})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            turn.next_event(),
            Some(ProviderEvent::ModelRejected {
                requested_model: "gpt-example".into()
            })
        );
        assert!(turn.take_model_observation().is_none());
    }

    #[test]
    fn a_completed_failure_cannot_offer_replay_after_a_runtime_effect() {
        let mut turn = TurnStream::new("thread", 1).unwrap();
        turn.receive(
            &json!({"id":1,"result":{"turn":{"id":"turn","status":"inProgress"}}}).to_string(),
        )
        .unwrap();
        turn.fence_model_replay();
        turn.receive(
            &json!({"method":"turn/completed","params":{"threadId":"thread",
                "turn":{"id":"turn","status":"failed","error":{"class":"model_unavailable","requestedModel":"gpt-example","reportedModel":"gpt-example"}}}})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            turn.next_event(),
            Some(ProviderEvent::FailedWith(ModelUnavailable))
        );
        assert!(turn.take_model_observation().is_none());
    }
}
