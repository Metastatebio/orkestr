//! Reserved WhatsApp egress context. It binds the automatic reply routes of
//! the Core sender's enrolled bindings and never holds provider authority.
//!
//! The egress service authenticates with its own machine credential. A live
//! predecessor is `Busy`; an expired or retired one is replaced in the same
//! writer transaction that discovers it. See [`route`] for how the routes of
//! the manifest bindings move between incarnations.
use super::timer_supervisor::empty_provider_context;
use super::*;

mod route;
pub use route::{whatsapp_egress_fence, EgressRoute};

/// How long a renewed egress machine session is valid.
pub const WHATSAPP_EGRESS_SESSION_S: i64 = 12 * 3600;

pub(super) const NAMESPACE: &str = "orkestr:whatsapp-egress";
pub(super) const KEY: &str = "core-whatsapp-sender";

impl Context {
    fn require_whatsapp_egress(&self) -> Result<()> {
        if self.namespace == NAMESPACE && self.key == KEY {
            Ok(())
        } else {
            Err(RuntimeStoreError::Fenced)
        }
    }
}

/// The stable automatic reply route of one binding of the owner's account.
pub fn whatsapp_egress_route_id(owner: &OwnerId, account: &str, binding_id: &str) -> Uuid {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(
        serde_json::json!([
            "orkestr-whatsapp-egress-route-v1",
            owner,
            account,
            binding_id
        ])
        .to_string(),
    );
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

impl Store {
    /// Trusted local egress service only. Machine auth, predecessor discovery
    /// and replacement share one writer transaction.
    pub async fn authorize_whatsapp_egress_supervisor(&self, credential: &str) -> Result<Store> {
        let (tx, bound) = self
            .prepare_reserved_supervisor(credential, NAMESPACE, KEY)
            .await?;
        tx.commit().await.map_err(db)?;
        Ok(bound)
    }

    /// Seconds until the egress machine session ends.
    pub async fn whatsapp_egress_credential_left(&self) -> Result<i64> {
        let c = self.context()?;
        c.require_whatsapp_egress()?;
        sqlx::query_scalar("SELECT expires_at-unixepoch() FROM auth_sessions WHERE token_hash=? AND owner_id=? AND expires_at>unixepoch()")
            .bind(&c.token_hash).bind(c.owner.to_string()).fetch_optional(&self.pool).await.map_err(db)?.ok_or(RuntimeStoreError::Unauthorized)
    }

    /// Renew a still-current egress machine session for a bounded twelve-hour
    /// window. Expiry and revocation are never revived.
    pub async fn renew_whatsapp_egress_credential(&self) -> Result<i64> {
        let c = self.context()?;
        c.require_whatsapp_egress()?;
        let mut tx = self.begin_writer().await?;
        c.validate(&mut tx).await?;
        empty_provider_context(&mut tx, &c.id).await?;
        let expiry: i64 = sqlx::query_scalar("UPDATE auth_sessions SET expires_at=max(expires_at,unixepoch()+?) WHERE token_hash=? AND owner_id=? AND expires_at>unixepoch() RETURNING expires_at")
            .bind(WHATSAPP_EGRESS_SESSION_S).bind(&c.token_hash).bind(c.owner.to_string()).fetch_optional(&mut *tx).await.map_err(db)?.ok_or(RuntimeStoreError::Unauthorized)?;
        tx.commit().await.map_err(db)?;
        Ok(expiry)
    }

    /// Negative-only graceful release after the sender stopped.
    pub async fn retire_whatsapp_egress_supervisor(&self) -> Result<()> {
        let c = self.context()?;
        c.require_whatsapp_egress()?;
        let mut tx = self.begin_writer().await?;
        if !c.reserved_lease_live(&mut tx, NAMESPACE, KEY).await? {
            return Ok(());
        }
        c.authenticate(&mut tx).await?;
        sqlx::query("UPDATE production_supervisors SET lease_deadline_ms=0 WHERE context_id=? AND incarnation_id=? AND generation=?")
            .bind(&c.id).bind(&c.incarnation).bind(c.generation).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)
    }
}

#[cfg(test)]
mod tests;
