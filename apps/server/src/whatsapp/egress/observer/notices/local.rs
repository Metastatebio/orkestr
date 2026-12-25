use super::*;
use crate::whatsapp::egress::{local_reply_mirror as mirror, observer::answers::accepted};
use orkestr_v2_store_sqlite::whatsapp_egress::LocalInput;

pub(super) async fn discover<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<(), ObserverError> {
    let after = state.local_after.max(pass.binding.policy.switched_sequence);
    let inputs = pass.view.local_inputs(after, 50).await?;
    if inputs.is_empty() {
        return Ok(());
    }
    for input in inputs {
        state.local_after = state.local_after.max(input.sequence);
        if refusal_queued(pass.ledger, &input.message_id) {
            continue;
        }
        let arrival = restore::seconds(input.admitted_ms);
        let mut row = InputState {
            remote_id: input.message_id.clone(),
            phase: "running".into(),
            text: Some(input.text.clone()),
            intake_text: Some(input.text.clone()),
            author: Some(json!({
                "role": input.role, "source": input.source, "label": input.label,
                "group_mirror": input.group_mirror
            })),
            chat_id: Some(json!(pass.binding.scope.chat_id)),
            account_id: Some(json!(pass.binding.scope.account_id)),
            public_thread_id: Some(json!(pass.binding.scope.binding_id)),
            arrived_at: Some(arrival),
            queued_at: Some(arrival),
            intake: Some(json!({
                "message_id": input.message_id, "event_id": input.event_id, "sequence": input.sequence
            })),
            cursor: Some(input.sequence - 1),
            ..InputState::default()
        };
        if let Some(evidence) = pass.view.whatsapp_recovery(&input.message_id).await? {
            restore::apply(&mut row, &evidence, pass.ledger);
        }
        state.local_inputs.insert(input.message_id.clone(), input);
        state.rows.push(row);
    }
    state.rows.sort_by_key(|row| {
        row.intake
            .as_ref()
            .and_then(|intake| intake["sequence"].as_i64())
    });
    Ok(())
}

pub(in crate::whatsapp::egress) fn refusal_queued(ledger: &EgressLedger, input: &str) -> bool {
    let notice = uuid5(NOTICE, input).to_string();
    let (_, reply) = mirror::copy_ids(input, &notice);
    ledger.contains("local_reply_mirror", &reply.to_string())
}

pub(super) async fn output<V: CoreView>(
    pass: &Pass<'_, V>,
    input: &LocalInput,
    export: &NoticeExport,
    recent: &[Lang],
) -> Result<Option<Output>, ObserverError> {
    if export.kind != "final" {
        return Ok(None);
    }
    let text = export.message["text"].as_str().unwrap_or_default();
    let author = mirror::LocalAuthor {
        role: &input.role,
        source: Some(&input.source),
        label: Some(&input.label),
        group_mirror: input.group_mirror,
        connected_assistant_label: input.connected_assistant_label.as_deref(),
    };
    let id = export.export_id.to_string();
    let message = mirror::LocalFinal {
        id: &id,
        text,
        notice: true,
        ..Default::default()
    };
    if !mirror::wanted(&author, &message) {
        return Ok(None);
    }
    let footer = accepted::needs_you(pass.view, text).await;
    let binding = pass.binding;
    let goals = binding.goals_line().await;
    let copy = mirror::copy(&mirror::GroupCopy {
        input: &input.message_id,
        request: &input.text,
        author,
        message,
        lang: notices::language_for(
            Some(&input.text),
            notices::chat_role(Some(&input.role)),
            recent,
        ),
        audience: binding.audience,
        routine: binding.routine,
        footer: footer.as_ref(),
        goals: goals.as_deref(),
    });
    let kind = kinds::kind("local_reply_mirror").expect("registered local mirror");
    binding.pseudo_timer_output(kind, &copy).map_err(Into::into)
}
