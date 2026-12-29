//! Messages the owner's connected apps wrote into the conversation.
//!
//! The chat gets each one once, shortened, under the app's label, and then the
//! answer. A chat with other people gets one line without the text and no
//! answer: what the app wrote, or the answer to it, can be private. Whether the
//! chat has other people is read when the message is shown and again before
//! its answer; if someone came in between, one line stands for the answer. When
//! the app itself asked for WhatsApp delivery the answer goes to any chat, and
//! one with other people gets no line. The lines have a kind of their own, so a
//! later pass or start knows that nothing more is due, also when the other
//! people have left since.
use super::super::super::adapter_exports::{self, app_label, app_notice, app_text, web_excerpt};
use super::super::{CoreView, ObserverError, Pass};
use super::{kind_of, web, AppOrigin, Emit, State, Watch};
use orkestr_v2_store_sqlite::whatsapp_egress::ConnectedAppMessage;

const NOTICE: &str = "connected_app_notice";
/// How long a message whose app asked for the delivery can still be shown.
const ASKED_SHOWN_MS: i64 = 60 * 60 * 1000;

/// Shows `message` with its `text`, unless it was, and awaits its answer.
pub(super) async fn show<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
    message: &ConnectedAppMessage,
    sequence: i64,
    text: &str,
) -> Result<Option<Emit>, ObserverError> {
    let app = app_label(&message.app);
    let export = |body: &str| {
        let identity = adapter_exports::ExportIdentity {
            model: Some("unreported".to_owned()),
            ..Default::default()
        };
        let id = &message.message_id;
        adapter_exports::web_mirror(id, body, pass.binding.audience, identity)
    };
    let id = export("").id.to_string();
    let body = app_text(&app, text, pass.binding.policy.attachments);
    let watch = Watch {
        message_id: message.message_id.clone(),
        sequence,
        event_id: None,
        cursor: sequence - 1,
        since_ms: message.admitted_ms,
        runs: Vec::new(),
        excerpt: web_excerpt(&body),
        operator_note: None,
        thread_ask: None,
        thread_name: None,
        internal_context: false,
        host_result: false,
        connected_app: Some(AppOrigin {
            label: app.clone(),
            delivery_asked: message.delivery_asked,
        }),
        progress: None,
    };
    let told = [&id, &withheld(pass, &watch, &app).id.to_string()]
        .iter()
        .any(|id| pass.ledger.contains(NOTICE, id));
    if told || web::has_watch(state, &watch.message_id) || web::answered(pass, &watch) {
        return Ok(None);
    }
    let mut shown = None;
    if !pass.ledger.contains("web_mirror", &id) {
        // Such a message can stay without any line, which a later start cannot
        // tell from one not shown yet.
        let late = message.delivery_asked && pass.now_ms - message.admitted_ms > ASKED_SHOWN_MS;
        if !late && pass.view.sees_app_texts().await? {
            shown = Some(Emit::Pseudo {
                files: Vec::new(),
                kind: kind_of("web_mirror"),
                export: export(&body),
            });
        } else if !message.delivery_asked {
            return Ok(Some(Emit::Pseudo {
                files: Vec::new(),
                kind: kind_of(NOTICE),
                export: export(&app_notice(&app)),
            }));
        }
    }
    state.watches.push(watch);
    Ok(shown)
}

/// `answer`, or the line that stands for it in a chat with other people.
pub(super) async fn guard<V: CoreView>(
    pass: &Pass<'_, V>,
    watch: &Watch,
    answer: Vec<Emit>,
) -> Result<Vec<Emit>, ObserverError> {
    let Some(app) = &watch.connected_app else {
        return Ok(answer);
    };
    let sent = answer
        .iter()
        .any(|emit| matches!(emit, Emit::Pseudo { .. }));
    if app.delivery_asked || !sent || pass.view.sees_app_texts().await? {
        return Ok(answer);
    }
    Ok(vec![Emit::Pseudo {
        files: Vec::new(),
        kind: kind_of(NOTICE),
        export: withheld(pass, watch, &app.label),
    }])
}

fn withheld<V>(pass: &Pass<'_, V>, watch: &Watch, app: &str) -> adapter_exports::PseudoExport {
    let text = format!("Answer to {app}: text in the app");
    let (audience, identity) = (pass.binding.audience, Default::default());
    adapter_exports::web_answer(
        &watch.labels(),
        &text,
        None,
        audience,
        false,
        None,
        identity,
    )
}
