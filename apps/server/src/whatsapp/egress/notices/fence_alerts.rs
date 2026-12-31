//! Alerts for a binding whose output Core refuses to queue.
//!
//! A refused Core route or a refused enqueue leaves every source row of the
//! binding pending. That is never silent: the refusal is diagnosed with
//! [`Store::whatsapp_core_route_refusal`] and raised as one
//! `ALERT whatsapp_egress_core_route_fenced` line naming the binding, the stage
//! and the failing check. The same binding, stage and reason alert once per
//! process, so a pass that repeats every second does not flood the journal.
//! A stage that passes again after an alert logs `core_route=open` once.

use orkestr_v2_store_sqlite::{whatsapp_egress::SendScope, AutomaticReplyProducer, Store};
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// The last alerted reason of each binding and stage.
static ALERTED: Mutex<BTreeMap<(String, Stage), String>> = Mutex::new(BTreeMap::new());

/// Where the refusal happened.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Stage {
    /// The route check before any source row is read.
    Route,
    /// The enqueue after the route check passed.
    Enqueue,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Self::Route => "route",
            Self::Enqueue => "enqueue",
        }
    }

    /// The reason when the route reads as open by the time it is diagnosed:
    /// a route that changed in between, or a refusal that is not a route
    /// check (the export plan) at enqueue.
    fn undiagnosed(self) -> &'static str {
        match self {
            Self::Route => "route_changed_since_check",
            Self::Enqueue => "export_refused",
        }
    }
}

fn short(binding: &str) -> String {
    binding.chars().take(8).collect()
}

/// Diagnose and alert a `Fenced` refusal of `scope`'s binding; returns the
/// reason.
pub async fn fenced(
    store: &Store,
    credential: &str,
    producer: &AutomaticReplyProducer,
    scope: &SendScope,
    stage: Stage,
) -> &'static str {
    let reason = match store
        .whatsapp_core_route_refusal(credential, producer, scope)
        .await
    {
        Ok(Some(reason)) => reason,
        Ok(None) => stage.undiagnosed(),
        Err(_) => "diagnosis_unavailable",
    };
    alert(&scope.binding_id, stage, reason);
    reason
}

/// Raise the alert unless this binding and stage already alerted it.
pub fn alert(binding: &str, stage: Stage, reason: &str) {
    let mut alerted = ALERTED.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (binding.to_owned(), stage);
    if alerted.get(&key).map(String::as_str) == Some(reason) {
        return;
    }
    eprintln!(
        "ALERT whatsapp_egress_core_route_fenced binding={} stage={} reason={reason}",
        short(binding),
        stage.label()
    );
    alerted.insert(key, reason.to_owned());
}

/// The stage passed for `binding`: log once that an alerted stage recovered.
pub fn open(binding: &str, stage: Stage) {
    let mut alerted = ALERTED.lock().unwrap_or_else(PoisonError::into_inner);
    if alerted.remove(&(binding.to_owned(), stage)).is_some() {
        eprintln!(
            "whatsapp_egress core_route=open binding={} stage={}",
            short(binding),
            stage.label()
        );
    }
}

/// The alerted reason of `binding` at `stage`, while it has not recovered.
pub fn alerted(binding: &str, stage: Stage) -> Option<String> {
    ALERTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&(binding.to_owned(), stage))
        .cloned()
}
