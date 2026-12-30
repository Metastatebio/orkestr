//! A Codex chat turn the provider rejected for its model.
//!
//! Core owns run evidence and window closure. The decision waits for the
//! window to close, then closes the input with the English model notice.

use super::export::{Notice, Refuse};
use super::observe::own;
use super::state::InputState;
use super::{field, text, CoreView, Flow, Pass, CLOSE_WAIT_S};
use crate::whatsapp::egress::notices::model_unavailable_text;
use serde_json::Value;
use std::collections::BTreeSet;

const KIND: &str = "model_unavailable";

/// A model name fit to show in the chat.
fn model_name(value: Option<&str>) -> Option<&str> {
    value.filter(|v| {
        *v != "default"
            && v.chars().count() <= 120
            && v.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
            && !v.to_lowercase().contains("fable")
    })
}

impl<C: CoreView> Pass<'_, C> {
    /// True when the rejection is settled or still waits for the window to close.
    pub(crate) async fn model_unavailable(
        &mut self,
        data: &mut InputState,
        deep: Option<&Value>,
        ids: &BTreeSet<String>,
        caught_up: bool,
    ) -> Flow<bool> {
        let Some(deep) = own(deep, ids) else {
            return Ok(false);
        };
        if !matches!(text(Some(deep), "phase"), Some("failed" | "cancelled"))
            || text(field(Some(deep), "failure"), "class") != Some(KIND)
        {
            return Ok(false);
        }
        if !caught_up {
            return Ok(true);
        }
        let models = field(Some(deep), "models");
        let model = [
            text(models, "refused_model"),
            text(models, "resolved_model"),
        ]
        .into_iter()
        .find_map(model_name)
        .unwrap_or("unknown")
        .to_owned();
        let now = self.now;
        let before = self.since(data, |d| &mut d.model_failure_seen_at);
        let current = match self.own_window_state_now(data).await {
            Ok(state) => state,
            Err(error) if error.code == "window_reconciling" => {
                Some("reconciliation_required".into())
            }
            Err(error) => return Err(error.into()),
        };
        if current.as_deref().is_some_and(|s| s != "closed") && now - before < CLOSE_WAIT_S {
            return Ok(true);
        }
        let how = Refuse {
            alert: false,
            notice: Some(Notice::text(model_unavailable_text(&model))),
            alert_model: Some(model.clone()),
        };
        self.refuse(data, &format!("{KIND}:{model}"), how).await;
        Ok(true)
    }
}
