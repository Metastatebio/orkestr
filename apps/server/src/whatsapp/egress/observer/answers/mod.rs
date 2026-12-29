//! Accepted answers: replies to a person's input, timer and ledger
//! continuation finals, owner web messages and their answers, returned
//! thread-ask answers and task updates.
//!
//! Each pass discovers new sources after the binding's switch sequence,
//! then drives every awaited answer: it matches the source's runs by its
//! source tuple in the journal, reads the run's canonical accepted result
//! and renders it through the adapter export stage and the relay stage. The
//! cursors and watches are an in-memory cache: a fresh state scans again
//! from the switch sequence and skips outputs the egress ledger already
//! holds.

pub mod accepted;
mod apps;
pub mod inputs;
pub mod thread_ask;
pub mod timers;
pub mod web;

use super::super::adapter_exports::{self, ExportIdentity, PseudoExport};
use super::super::kinds::{self, Kind};
use super::super::replies;
use super::{Action, CoreAction, CoreView, ObserverError, Pass};
use crate::whatsapp::rendering::{FooterDelivery, ObservedAgent};
use orkestr_v2_contracts::AttachmentReference;
use orkestr_v2_store_sqlite::whatsapp_egress::HOST_RESULT_ANSWER;
use uuid::Uuid;

/// What a sub-step decided, before the relay stage.
#[derive(Clone, Debug, PartialEq)]
pub enum Emit {
    /// A pseudo timer export (the relay's timer path).
    Pseudo {
        kind: &'static Kind,
        export: PseudoExport,
        files: Vec<AttachmentReference>,
    },
    /// An answer to a person's WhatsApp input (the relay's route path).
    Route {
        kind: &'static Kind,
        export_id: Uuid,
        text: String,
        identity: ExportIdentity,
        files: Vec<AttachmentReference>,
    },
    /// Nothing is sent: a silent answer, a skip or a dropped watch.
    Decide {
        kind: &'static Kind,
        subject: String,
        reason: String,
    },
    Core(CoreAction),
    /// Withdraw these outputs as far as they are unsent: a newer one says more.
    Replace(Vec<String>),
}

impl Emit {
    pub fn decide(kind: &str, subject: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Decide {
            kind: kind_of(kind),
            subject: subject.into(),
            reason: reason.into(),
        }
    }
}

pub fn kind_of(id: &str) -> &'static Kind {
    kinds::kind(id).expect("registered answer kind")
}

/// An awaited answer of a web message, a returned thread-ask answer or an
/// internal task update (the adapter's `web_watch` row).
#[derive(Clone, Debug, PartialEq)]
pub struct Watch {
    pub message_id: String,
    pub sequence: i64,
    pub event_id: Option<String>,
    pub cursor: i64,
    pub since_ms: i64,
    pub runs: Vec<String>,
    pub excerpt: String,
    /// Recorded at mirror time for web messages: an operator note's silent
    /// answer is acknowledged with "Noted.".
    pub operator_note: Option<bool>,
    /// The thread-ask ID and the answering thread's name.
    pub thread_ask: Option<String>,
    pub thread_name: Option<String>,
    pub internal_context: bool,
    /// The internal context is a host tool result or a note.
    pub host_result: bool,
    /// The connected app that wrote it: no progress, and the answer goes only
    /// to a chat that may see it or when the app asked for that.
    pub connected_app: Option<AppOrigin>,
    pub progress: Option<super::super::inrun::state::WebWatchState>,
}

/// The app behind an awaited message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppOrigin {
    pub label: String,
    /// The app itself asked for the answer to go to WhatsApp.
    pub delivery_asked: bool,
}

impl Watch {
    pub fn labels(&self) -> adapter_exports::Watch {
        adapter_exports::Watch {
            message_id: self.message_id.clone(),
            excerpt: self.excerpt.clone(),
            thread_name: self.thread_name.clone(),
            thread_ask: self.thread_ask.is_some(),
            internal_context: self.internal_context,
        }
    }

    /// The kind its answer is queued as.
    pub fn answer_kind(&self, noted: bool) -> &'static Kind {
        kind_of(if self.host_result {
            HOST_RESULT_ANSWER
        } else if self.internal_context {
            "task_update"
        } else if self.thread_ask.is_some() {
            "thread_ask_answer"
        } else if noted {
            "web_answer_noted"
        } else {
            "web_answer"
        })
    }
}

/// The answer slice's rebuildable state.
#[derive(Debug, Default)]
pub struct State {
    pub web_cursor: Option<i64>,
    pub thread_ask_cursor: Option<i64>,
    pub timer_cursor: Option<i64>,
    pub input_cursor: Option<i64>,
    pub local_cursor: Option<i64>,
    /// Awaited web, thread-ask and task-update answers in adoption order.
    pub watches: Vec<Watch>,
    /// The last pass finished some of them, or moved on in the messages or
    /// the journal, and the next can go on at once.
    pub behind: bool,
    pub timers: Vec<inputs::InputWatch>,
    pub inputs: Vec<inputs::InputWatch>,
    pub local: Vec<inputs::InputWatch>,
    /// Sub-steps that failed in the last pass, with the error.
    pub errors: Vec<(&'static str, String)>,
}

impl State {
    /// An answer of a known run is not queued yet (its read may have failed).
    pub fn pending(&self) -> bool {
        let inputs = self.inputs.iter().chain(&self.timers).chain(&self.local);
        inputs.map(|watch| &watch.runs).any(|runs| !runs.is_empty())
            || self.watches.iter().any(|watch| !watch.runs.is_empty())
    }

    pub(super) fn clear_requested_accepts(&mut self) {
        for watch in self
            .inputs
            .iter_mut()
            .chain(&mut self.timers)
            .chain(&mut self.local)
        {
            watch.accept_requested = None;
        }
    }

    pub(super) fn retry_accept(&mut self, action: &CoreAction) {
        if let CoreAction::Accept { run_id, .. } = action {
            for watch in self
                .inputs
                .iter_mut()
                .chain(&mut self.timers)
                .chain(&mut self.local)
            {
                if watch.accept_requested.as_deref() == Some(run_id) {
                    watch.accept_requested = None;
                }
            }
        }
    }

    pub(super) fn follow_readmitted(
        &mut self,
        original: &str,
        message: &str,
        event: &str,
        sequence: i64,
        now_ms: i64,
        local: Option<&orkestr_v2_store_sqlite::whatsapp_egress::LocalInput>,
    ) {
        let (watches, origin) = match local {
            Some(input) => (
                &mut self.local,
                inputs::Origin::Local(Box::new(input.clone())),
            ),
            None => (&mut self.inputs, inputs::Origin::Person),
        };
        watches.retain(|watch| {
            watch.original_input.as_deref().unwrap_or(&watch.message_id) != original
        });
        let mut watch = inputs::InputWatch::new(message, event, sequence, now_ms, origin);
        watch.original_input = Some(original.to_owned());
        watches.push(watch);
    }

    fn start(&self, cursor: Option<i64>, pass_switch: i64) -> i64 {
        cursor.unwrap_or(pass_switch)
    }
}

/// Run every answer sub-step once and return the emits in order.
pub async fn emits<V: CoreView>(pass: &Pass<'_, V>, state: &mut State) -> Vec<Emit> {
    let mut out = Vec::new();
    state.errors.clear();
    let steps: [&'static str; 7] = [
        "inputs",
        "local_inputs",
        "timers",
        "discover_web",
        "thread_ask",
        "drive_web",
        "drive_timers",
    ];
    for name in steps {
        let result = match name {
            "inputs" => inputs::drive_inputs(pass, state).await,
            "local_inputs" => inputs::drive_local(pass, state).await,
            "timers" => timers::discover(pass, state).await,
            "discover_web" => web::discover(pass, state).await,
            "thread_ask" => thread_ask::discover(pass, state).await,
            "drive_web" => web::drive(pass, state).await,
            _ => timers::drive(pass, state).await,
        };
        match result {
            Ok(emits) => out.extend(emits),
            Err(error) => state.errors.push((name, format!("{error:?}"))),
        }
    }
    out
}

/// One pass of the answer slice.
pub async fn step<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Action>, ObserverError> {
    let emits = emits(pass, state).await;
    let mut actions = Vec::with_capacity(emits.len());
    for emit in emits {
        if let Some(action) = action(pass, emit)? {
            actions.push(action);
        }
    }
    Ok(actions)
}

/// The relay stage for one emit; `None` when the output is already in the
/// egress ledger.
pub fn action<V>(pass: &Pass<'_, V>, emit: Emit) -> Result<Option<Action>, ObserverError> {
    let binding = pass.binding;
    match emit {
        Emit::Pseudo {
            kind,
            export,
            files,
        } => {
            if pass.ledger.contains(kind.id, &export.id.to_string()) {
                return Ok(None);
            }
            Ok(Some(match binding.pseudo_timer_output(kind, &export)? {
                Some(output) => Action::Queue { output, files },
                None => Action::decide(kind, export.id.to_string(), "no_reply"),
            }))
        }
        Emit::Route {
            kind,
            export_id,
            text,
            identity,
            files,
        } => {
            if pass.ledger.contains(kind.id, &export_id.to_string()) {
                return Ok(None);
            }
            let relay = &binding.policy.relay;
            let footer = (relay.append_debug_footer && !relay.footer_suppressed).then(|| {
                let agent = ObservedAgent {
                    provider: identity.provider.as_deref(),
                    model: identity.model.as_deref(),
                    effort: identity.observed_reasoning_effort.as_deref(),
                    ..ObservedAgent::default()
                };
                binding.footer.block(Some((agent, FooterDelivery::Final)))
            });
            let output = replies::route_output(kind, export_id, &text, footer.as_deref(), relay)?;
            Ok(Some(match output {
                Some(output) => Action::Queue { output, files },
                None => Action::decide(kind, export_id.to_string(), "no_reply"),
            }))
        }
        Emit::Decide {
            kind,
            subject,
            reason,
        } => Ok(Some(Action::decide(kind, subject, reason))),
        Emit::Core(action) => Ok(Some(Action::Core(action))),
        Emit::Replace(effects) => Ok(Some(Action::Withdraw {
            effects,
            reason: "overtaken_by_newer",
        })),
    }
}
