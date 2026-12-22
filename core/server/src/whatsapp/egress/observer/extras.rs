//! Core reads the work-notice slice needs beyond [`CoreView`].

use super::replay::{key, ReplayView};
use super::store_view::StoreView;
use super::view::{CoreView, ViewError, ViewResult};
use orkestr_v2_store_sqlite::ResourceError;
use serde_json::Value;
use std::future::Future;

/// Extra in-process reads of the work-notice and acknowledgement slices.
pub trait ExtrasView: CoreView {
    /// `GET /ledger/whatsapp-activity`: `{"conversation_id", "rows"}`.
    fn whatsapp_activity(&self) -> impl Future<Output = ViewResult<Value>> + Send;
}

impl ExtrasView for StoreView<'_> {
    async fn whatsapp_activity(&self) -> ViewResult<Value> {
        let rows = self
            .store
            .ledger_whatsapp_activity(self.credential, &self.owner, &self.conversation)
            .await
            .map_err(|error| match error {
                ResourceError::Unauthorized => ViewError::status(403, "adapter_required"),
                ResourceError::NotFound => ViewError::not_found(),
                _ => ViewError::status(503, "store_unavailable"),
            })?;
        Ok(serde_json::json!({"conversation_id": self.conversation, "rows": rows}))
    }
}

impl ExtrasView for ReplayView {
    async fn whatsapp_activity(&self) -> ViewResult<Value> {
        self.ok(key("GET", "/ledger/whatsapp-activity", &[], None))
    }
}
