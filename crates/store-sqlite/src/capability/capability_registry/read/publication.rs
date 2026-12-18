//! Apps catalog publication under an individual dispatch receipt.
use super::*;
use serde::Serialize;

pub const PERMISSION: &str = "core:write:app-links";
const EVENT: &str = "internal.app_links_published";
const UNCHANGED: &str = "internal.app_links_unchanged";

#[derive(Deserialize, Serialize)]
struct Publication {
    catalog: Option<String>,
    changed: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PublicationReceipt {
    pub invocation: Uuid,
    pub changed: bool,
}

async fn latest(tx: &mut SqliteConnection, owner: &OwnerId) -> Result<Option<Publication>> {
    let payload: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM capability_events WHERE owner_id=? AND event_name=?
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(owner.to_string())
    .bind(EVENT)
    .fetch_optional(tx)
    .await
    .map_err(unavailable)?;
    payload.as_deref().map(parse_json).transpose()
}

impl Store {
    pub async fn published_app_links(&self, owner: &OwnerId) -> Result<Option<String>> {
        let mut connection = self.pool.acquire().await.map_err(unavailable)?;
        Ok(latest(&mut connection, owner)
            .await?
            .and_then(|row| row.catalog))
    }

    /// Validate the dispatch authority again under the same writer lock that
    /// records the publication. Loading the source inside this lock orders
    /// concurrent invocations, including when the Host has replaced the source.
    pub async fn publish_app_links(
        &self,
        token: &str,
        load: impl FnOnce(bool) -> Result<(String, Option<String>)> + Send + 'static,
    ) -> Result<PublicationReceipt> {
        if !hex64(token) || self.check_capability_lock_operations().is_err() {
            return Err(ResourceError::NotFound);
        }
        let mut tx = self.registry_write().await?;
        let hash = crate::digest(token);
        let scope = token_scope(&mut tx, &hash, now_ms()).await?;
        let domains: Vec<String> = parse_json(&scope.domains)?;
        if !scope.eligible || !domains.iter().any(|entry| entry == PERMISSION) {
            return Err(ResourceError::NotFound);
        }
        // A read token or a grant for another tool cannot publish the catalog.
        // Joining the binding also excludes credentials from the old runner.
        let key: String = sqlx::query_scalar(
            "SELECT a.invocation_id FROM capability_read_tokens t
             JOIN capability_audit a ON a.seq=t.receipt_seq
             JOIN capability_dispatch_bindings d ON d.receipt_seq=a.seq
             JOIN capability_versions v ON v.seq=a.capability_seq
             WHERE t.token_hash=? AND v.capability_id='orkestr.app-links'
               AND a.operation='install' AND d.watcher_activation IS NULL",
        )
        .bind(&hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?
        .ok_or(ResourceError::NotFound)?;
        let owner: OwnerId = parse_text(&scope.owner_id)?;
        let invocation = Uuid::parse_str(&key).map_err(unavailable)?;
        let previous: Option<String> = sqlx::query_scalar(
            "SELECT payload FROM capability_events
             WHERE owner_id=? AND event_name IN (?,?) AND event_key=?",
        )
        .bind(&scope.owner_id)
        .bind(EVENT)
        .bind(UNCHANGED)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        if let Some(payload) = previous {
            let record: Publication = parse_json(&payload)?;
            return Ok(PublicationReceipt {
                invocation,
                changed: record.changed,
            });
        }

        let current = latest(&mut tx, &owner).await?;
        let has_publication = current.is_some();
        let (catalog, baseline) = tokio::task::spawn_blocking(move || load(has_publication))
            .await
            .map_err(unavailable)??;
        if !token_scope(&mut tx, &hash, now_ms()).await?.eligible {
            return Err(ResourceError::NotFound);
        }
        let prior = current.and_then(|record| record.catalog).or(baseline);
        let changed = prior.as_ref() != Some(&catalog);
        let publish = changed || !has_publication;
        let payload = json(&Publication {
            catalog: publish.then_some(catalog),
            changed,
        })?;
        let event = if publish { EVENT } else { UNCHANGED };
        super::super::runner::append_event(&mut tx, &owner, event, &key, &payload, now_ms())
            .await?;
        self.commit_registry_write(tx).await?;
        Ok(PublicationReceipt {
            invocation,
            changed,
        })
    }
}
