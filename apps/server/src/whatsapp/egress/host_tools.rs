//! Granted host-tool capabilities behind `/model`, `/switch` and `/lanes`.
//!
//! These commands need host resources only Root may touch: the model-switch
//! tool with its record directory, and the coordinator's lane file. Core
//! reaches them only as granted host-tool capabilities (ADR 0003 and 0004):
//! [`MODEL_SWITCH`] with the operations `run` (one argument list, the result
//! `{code, stdout, stderr}`) and `history` (`{records: [...]}`, newest first),
//! and [`COORDINATOR_LANES`] with `read` (`{file: <lowercase hex> | null}`,
//! `null` for a missing or untrusted file). The manifests live under
//! `capabilities/orkestr.whatsapp-model-switch` and `capabilities/orkestr.coordinator-lanes`.
//!
//! [`HostToolGateway`] is Core's side of one call; [`GatewaySwitchTool`] and
//! [`lanes_file`] adapt it to the handlers in [`super::commands`], whose
//! reply texts stay byte-identical. Core queues calls and consumes settled
//! results through the private capability registry.

use super::commands::{PyJson, SwitchTool, ToolOutput};
use orkestr_v2_contracts::ConversationId;
use serde_json::{json, Value};

/// The model-switch host tool.
pub const MODEL_SWITCH: &str = "orkestr.whatsapp-model-switch";
/// The coordinator lane reader; its chat grant also enables `/lanes` capture.
pub const COORDINATOR_LANES: &str = orkestr_v2_store_sqlite::whatsapp_ingress::LANES_CAPABILITY;
/// The adapter's answer when the tool is not configured on the host.
pub const NOT_CONFIGURED: &str =
    "model switching is not configured on this host (ORKESTR_V2_ADAPTER_MODEL_SWITCH)";

/// One host-tool call. The conversation is the Core-attested caller; it is
/// never part of the arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct HostToolCall<'a> {
    pub capability: &'static str,
    pub operation: &'static str,
    pub conversation: &'a ConversationId,
    pub arguments: Value,
    /// The adapter's timeout for this call.
    pub timeout_s: u64,
}

/// Why a call produced no result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostToolError {
    /// Not granted to the chat, not active or no gateway.
    Unavailable,
    /// The call outlived its timeout.
    TimedOut,
    /// The runner failed or returned an invalid result.
    Failed,
}

/// Core's side of the capability gateway for one host-tool call.
pub trait HostToolGateway: Send {
    fn call(&mut self, call: &HostToolCall<'_>) -> Result<Value, HostToolError>;
}

/// The gateway a pass may use; `None` on a host without one.
pub type Gateway<'a> = Option<&'a mut (dyn HostToolGateway + 'static)>;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Operation {
    pub capability: &'static str,
    pub name: &'static str,
    pub arguments: Value,
    pub timeout_seconds: u64,
}

#[derive(Default)]
pub(super) struct DeferredGateway {
    pub results: Vec<(Operation, Result<Value, HostToolError>)>,
    pub missing: Option<Operation>,
}

impl HostToolGateway for DeferredGateway {
    fn call(&mut self, call: &HostToolCall<'_>) -> Result<Value, HostToolError> {
        let operation = Operation {
            capability: call.capability,
            name: call.operation,
            arguments: call.arguments.clone(),
            timeout_seconds: call.timeout_s,
        };
        if let Some((_, result)) = self
            .results
            .iter()
            .find(|(previous, _)| *previous == operation)
        {
            return result.clone();
        }
        self.missing.get_or_insert(operation);
        Err(HostToolError::Unavailable)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn request(
    store: &orkestr_v2_store_sqlite::Store,
    owner: &orkestr_v2_contracts::OwnerId,
    conversation: &ConversationId,
    binding_id: &str,
    message: &orkestr_v2_contracts::MessageId,
    source: orkestr_v2_store_sqlite::capability_registry::core_calls::CallSource,
    operation: &Operation,
) -> Result<Option<Result<Value, HostToolError>>, orkestr_v2_store_sqlite::ResourceError> {
    use orkestr_v2_contracts::capability::registry::InvocationOutcome;
    use orkestr_v2_store_sqlite::capability_registry::core_calls::{
        CoreCallRequest, CoreCallStatus,
    };

    let status = store
        .request_core_call(CoreCallRequest {
            owner,
            conversation,
            binding_id,
            message,
            source,
            capability: operation.capability,
            operation: operation.name,
            arguments: &operation.arguments,
            timeout_seconds: operation.timeout_seconds,
        })
        .await?;
    Ok(match status {
        CoreCallStatus::Pending => None,
        CoreCallStatus::Unavailable => Some(Err(HostToolError::Unavailable)),
        CoreCallStatus::Finished(InvocationOutcome::TimedOut, _) => {
            Some(Err(HostToolError::TimedOut))
        }
        CoreCallStatus::Finished(InvocationOutcome::Succeeded, Some(value)) => Some(Ok(value)),
        CoreCallStatus::Finished(_, _) => Some(Err(HostToolError::Failed)),
    })
}

/// The adapter's switch-tool timeout per call kind.
fn timeout(kind: &str) -> u64 {
    match kind {
        "dry" => 90,
        "apply" => 180,
        _ => 45,
    }
}

/// [`SwitchTool`] over [`MODEL_SWITCH`].
pub struct GatewaySwitchTool<'a> {
    pub gateway: Gateway<'a>,
    pub conversation: &'a ConversationId,
}

impl SwitchTool for GatewaySwitchTool<'_> {
    fn call(&mut self, args: &[String], kind: &str) -> ToolOutput {
        let failed = |code: i32, stderr: &str| ToolOutput {
            code,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        };
        let Some(gateway) = self.gateway.as_deref_mut() else {
            return failed(127, NOT_CONFIGURED);
        };
        let result = gateway.call(&HostToolCall {
            capability: MODEL_SWITCH,
            operation: "run",
            conversation: self.conversation,
            arguments: json!({ "args": args }),
            timeout_s: timeout(kind),
        });
        match result {
            Ok(value) => match (
                value.get("code").and_then(Value::as_i64),
                value.get("stdout").and_then(Value::as_str),
                value.get("stderr").and_then(Value::as_str),
            ) {
                (Some(code), Some(stdout), Some(stderr)) => ToolOutput {
                    code: i32::try_from(code).unwrap_or(126),
                    stdout: stdout.to_owned(),
                    stderr: stderr.to_owned(),
                },
                _ => failed(126, "could not run the tool (InvalidResult)"),
            },
            Err(HostToolError::Unavailable) => failed(127, NOT_CONFIGURED),
            Err(HostToolError::TimedOut) => failed(124, "timed out"),
            Err(HostToolError::Failed) => failed(126, "could not run the tool (GatewayError)"),
        }
    }

    fn history(&mut self) -> Vec<PyJson> {
        let Some(gateway) = self.gateway.as_deref_mut() else {
            return Vec::new();
        };
        let result = gateway.call(&HostToolCall {
            capability: MODEL_SWITCH,
            operation: "history",
            conversation: self.conversation,
            arguments: json!({}),
            timeout_s: timeout("status"),
        });
        match result {
            Ok(value) => value
                .get("records")
                .and_then(Value::as_array)
                .map(|records| {
                    records
                        .iter()
                        .filter(|record| record.is_object())
                        .map(PyJson::from)
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }
}

/// The lane file's bytes through [`COORDINATOR_LANES`], or `None` (the
/// adapter's missing or untrusted file).
pub fn lanes_file(gateway: Gateway<'_>, conversation: &ConversationId) -> Option<Vec<u8>> {
    let value = gateway?
        .call(&HostToolCall {
            capability: COORDINATOR_LANES,
            operation: "read",
            conversation,
            arguments: json!({}),
            timeout_s: 10,
        })
        .ok()?;
    hex(value.get("file")?.as_str()?)
}

/// Lowercase hexadecimal bytes.
fn hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    text.as_bytes()
        .chunks(2)
        .map(|pair| Some((digit(pair[0])? << 4) | digit(pair[1])?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whatsapp::egress::commands::{self, Author, SwitchPlan};
    use std::collections::VecDeque;
    use uuid::Uuid;

    /// A scripted gateway that records every call.
    #[derive(Default)]
    struct Fake {
        results: VecDeque<Result<Value, HostToolError>>,
        calls: Vec<(String, String, Value, u64)>,
    }

    impl HostToolGateway for Fake {
        fn call(&mut self, call: &HostToolCall<'_>) -> Result<Value, HostToolError> {
            self.calls.push((
                call.capability.to_owned(),
                call.operation.to_owned(),
                call.arguments.clone(),
                call.timeout_s,
            ));
            self.results.pop_front().expect("script exhausted")
        }
    }

    struct NoPending;

    impl commands::PendingStore for NoPending {
        fn pop(&mut self) -> Option<Value> {
            None
        }
        fn save(&mut self, _: Value) {}
    }

    fn conversation() -> ConversationId {
        ConversationId(Uuid::from_u128(7))
    }

    #[test]
    fn without_a_gateway_the_switch_answers_like_an_unconfigured_adapter() {
        let conversation = conversation();
        let mut tool = GatewaySwitchTool {
            gateway: None,
            conversation: &conversation,
        };
        let SwitchPlan::Tool(op) = commands::switch_plan("/model", Author::Owner, false) else {
            panic!("tool plan");
        };
        let text = commands::switch_reply(&op, "c", 0.0, &mut tool, &mut NoPending);
        assert_eq!(
            text,
            format!(
                "\u{274c} Could not read the model settings: {NOT_CONFIGURED}{}",
                commands::SWITCH_FOOTER
            )
        );
        assert!(lanes_file(None, &conversation).is_none());
    }

    #[test]
    fn switch_status_runs_through_the_gateway() {
        let conversation = conversation();
        let mut fake = Fake::default();
        let status = json!({
            "chats": [{"conversation": "c", "name": "Fixture", "provider": "codex",
                       "model": "gpt-6.1-sol", "effort": "high"}],
            "deep": {"codex gpt-6.1-sol": 1},
            "global_codex_default": {"model": "gpt-6.1-sol", "effort": null}
        });
        fake.results.push_back(Ok(json!({
            "code": 0, "stdout": status.to_string(), "stderr": ""
        })));
        let mut tool = GatewaySwitchTool {
            gateway: Some(&mut fake),
            conversation: &conversation,
        };
        let SwitchPlan::Tool(op) = commands::switch_plan("/model", Author::Owner, false) else {
            panic!("tool plan");
        };
        let text = commands::switch_reply(&op, "c", 0.0, &mut tool, &mut NoPending);
        assert_eq!(
            text,
            format!(
                "This chat (Fixture):\nAgent: codex gpt-6.1-sol, effort high{}",
                commands::SWITCH_FOOTER
            )
        );
        assert_eq!(
            fake.calls,
            vec![(
                MODEL_SWITCH.to_owned(),
                "run".to_owned(),
                json!({"args": ["--status", "--json"]}),
                45
            )]
        );
    }

    #[test]
    fn gateway_failures_map_to_the_adapter_exit_codes() {
        let conversation = conversation();
        let mut fake = Fake::default();
        fake.results.push_back(Err(HostToolError::TimedOut));
        fake.results.push_back(Err(HostToolError::Failed));
        fake.results.push_back(Ok(json!({"code": "x"})));
        fake.results.push_back(Err(HostToolError::Unavailable));
        fake.results
            .push_back(Ok(json!({"records": [{"kind": "switch"}, 3]})));
        let mut tool = GatewaySwitchTool {
            gateway: Some(&mut fake),
            conversation: &conversation,
        };
        let args = ["--status".to_owned()];
        let codes: Vec<(i32, String)> = (0..4)
            .map(|_| {
                let out = tool.call(&args, "dry");
                (out.code, out.stderr)
            })
            .collect();
        assert_eq!(
            codes,
            vec![
                (124, "timed out".to_owned()),
                (126, "could not run the tool (GatewayError)".to_owned()),
                (126, "could not run the tool (InvalidResult)".to_owned()),
                (127, NOT_CONFIGURED.to_owned()),
            ]
        );
        assert_eq!(tool.history().len(), 1);
        assert_eq!(fake.calls[0].3, 90);
    }

    #[test]
    fn lanes_read_returns_the_exact_file_bytes() {
        let conversation = conversation();
        let mut fake = Fake::default();
        fake.results
            .push_back(Ok(json!({"file": "7b22736368656d61223a317d"})));
        fake.results.push_back(Ok(json!({"file": null})));
        assert_eq!(
            lanes_file(Some(&mut fake), &conversation).as_deref(),
            Some(&b"{\"schema\":1}"[..])
        );
        assert!(lanes_file(Some(&mut fake), &conversation).is_none());
        assert_eq!(fake.calls[0].0, COORDINATOR_LANES);
        assert_eq!(fake.calls[0].1, "read");
    }
}
