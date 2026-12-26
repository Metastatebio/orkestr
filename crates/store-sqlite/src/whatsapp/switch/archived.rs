//! Archived chats of the route manifest that have no binding. A Core start
//! skips them, so one archived chat never holds up the others.
use super::{Handback, Handover, RouteManifest};
use crate::conversation::archive::archived_in;
use crate::db;
use orkestr_v2_application::Result;
use sqlx::SqliteConnection;
use std::collections::BTreeSet;

async fn has_binding(tx: &mut SqliteConnection, binding: &str) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings WHERE binding_id=?)")
        .bind(binding)
        .fetch_one(tx)
        .await
        .map_err(db)
}

/// The manifest's bindings that do not exist yet and whose chat is archived.
pub(super) async fn skipped_in(
    tx: &mut SqliteConnection,
    manifest: &RouteManifest,
    owner: &str,
) -> Result<BTreeSet<String>> {
    let mut skipped = BTreeSet::new();
    for binding in &manifest.bindings {
        if !has_binding(&mut *tx, &binding.binding_id).await?
            && archived_in(&mut *tx, owner, &binding.conversation_id)
                .await
                .map_err(db)?
        {
            skipped.insert(binding.binding_id.clone());
        }
    }
    Ok(skipped)
}

/// The manifest and its handover without the skipped bindings.
pub(super) fn without(
    manifest: &RouteManifest,
    handover: &Handover,
    skipped: &BTreeSet<String>,
) -> (RouteManifest, Handover) {
    let (mut manifest, mut handover) = (manifest.clone(), handover.clone());
    manifest
        .bindings
        .retain(|binding| !skipped.contains(&binding.binding_id));
    handover.bindings.retain(|id, _| !skipped.contains(id));
    (manifest, handover)
}

/// The handback without entries outside the cut whose binding never existed:
/// the host writes one for every chat of the manifest, skipped ones included.
pub(crate) async fn linked_handback_in(
    tx: &mut SqliteConnection,
    handback: &Handback,
    members: &BTreeSet<&str>,
) -> Result<Handback> {
    let mut linked = handback.clone();
    for binding in handback.bindings.keys() {
        if !members.contains(binding.as_str()) && !has_binding(&mut *tx, binding).await? {
            linked.bindings.remove(binding);
        }
    }
    Ok(linked)
}
