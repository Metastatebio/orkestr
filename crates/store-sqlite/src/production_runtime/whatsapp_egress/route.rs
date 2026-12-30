//! The automatic reply route of each manifest binding across egress
//! incarnations.
//!
//! Every Core start authorizes a new egress incarnation, and re-binding a
//! route to it advances the route generation and the permission revision.
//! The grant records the handover it was given under: the owner, the account,
//! the reviewed manifest and the export cut generation (the fence). On a re-bind:
//!
//! - **Same fence, still granted, Core still owns the account.** The grant
//!   carries to the new generation under the next revision, and every live
//!   input of the route moves with it. Queued and retry-waiting sends take the
//!   carried revision, so they dispatch after the restart. A send that was in
//!   flight is already `terminal_unknown` from the sender's retirement and is
//!   never written again.
//! - **Anything else** (another fence, a revoked or never granted route, the
//!   adapter route owning the account). The route stays disabled and the queued and
//!   retry-waiting sends of its inputs are refused, with `route_rebound`
//!   evidence where an attempt exists. This fails closed.
use super::*;
use orkestr_v2_contracts::{
    AutomaticReplyPermissionReceipt, AutomaticReplyPermissionRequest, ConversationId,
};

const GRANT_PREFIX: &str = "whatsapp-egress-grant:";

/// The handover a grant belongs to: owner, account, reviewed manifest and
/// export cut generation.
pub fn whatsapp_egress_fence(
    owner: &OwnerId,
    account: &str,
    manifest_sha256: &str,
    cut_generation: i64,
) -> String {
    crate::digest(
        &serde_json::json!([
            "orkestr-whatsapp-egress-fence-v2",
            owner,
            account,
            manifest_sha256,
            cut_generation
        ])
        .to_string(),
    )
}

fn grant_key(fence: &str, generation: i64) -> String {
    format!("{GRANT_PREFIX}{fence}:{generation}")
}

fn valid_fence(fence: &str) -> bool {
    fence.len() == 64
        && fence
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// One bound route and what the re-bind did with its queued sends.
pub struct EgressRoute {
    pub producer: AutomaticReplyProducer,
    /// Queued and retry-waiting sends carried to the new generation.
    pub carried: u64,
    /// Queued and retry-waiting sends refused because the grant did not carry.
    pub refused: u64,
}

struct RouteRow {
    generation: i64,
    permission_revision: i64,
    enabled: bool,
}

async fn record_grant(
    tx: &mut SqliteConnection,
    conversation: &ConversationId,
    route: Uuid,
    generation: i64,
    expected_revision: i64,
    fence: &str,
) -> Result<i64> {
    let revision = expected_revision
        .checked_add(1)
        .ok_or(RuntimeStoreError::InvalidInput)?;
    let changed = sqlx::query(
        "UPDATE automatic_reply_routes SET enabled=1,permission_revision=?
         WHERE id=? AND generation=? AND permission_revision=?",
    )
    .bind(revision)
    .bind(route.to_string())
    .bind(generation)
    .bind(expected_revision)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if changed != 1 {
        return Err(RuntimeStoreError::Conflict);
    }
    let request = AutomaticReplyPermissionRequest {
        route_id: route,
        expected_route_generation: generation,
        expected_permission_revision: expected_revision,
        request_key: grant_key(fence, generation),
        enabled: true,
    };
    let receipt = AutomaticReplyPermissionReceipt {
        conversation_id: conversation.clone(),
        route_id: route,
        route_generation: generation,
        permission_revision: revision,
        enabled: true,
        request_key: request.request_key.clone(),
    };
    sqlx::query("INSERT INTO automatic_reply_permissions VALUES(?,?,?,?)")
        .bind(route.to_string())
        .bind(&request.request_key)
        .bind(serde_json::to_string(&request).map_err(db)?)
        .bind(serde_json::to_string(&receipt).map_err(db)?)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    Ok(revision)
}

/// Whether the route's current grant was given under `fence` and still holds.
async fn granted_under(
    tx: &mut SqliteConnection,
    route: Uuid,
    row: &RouteRow,
    fence: &str,
) -> Result<bool> {
    if !row.enabled {
        return Ok(false);
    }
    let receipt: Option<String> = sqlx::query_scalar(
        "SELECT receipt_json FROM automatic_reply_permissions WHERE route_id=? AND request_key=?",
    )
    .bind(route.to_string())
    .bind(grant_key(fence, row.generation))
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    Ok(receipt
        .and_then(|json| serde_json::from_str::<AutomaticReplyPermissionReceipt>(&json).ok())
        .is_some_and(|receipt| {
            receipt.enabled
                && receipt.route_generation == row.generation
                && receipt.permission_revision == row.permission_revision
        }))
}

async fn core_owned(tx: &mut SqliteConnection, account: &str) -> Result<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_sender_accounts WHERE account_id=? AND owner_kind='core')",
    )
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)
}

/// Refuse the queued and retry-waiting sends of every input of the route.
async fn refuse_route_sends(tx: &mut SqliteConnection, route: Uuid) -> Result<u64> {
    let inputs = "SELECT id FROM automatic_reply_inputs WHERE route_id=?";
    sqlx::query(&format!(
        "INSERT INTO whatsapp_send_evidence(evidence_id,account_id,chat_id,observed_epoch,
          attempt_id,kind,outcome,observation_json,observed_ms,received_ms)
         SELECT 'route-rebound:' || s.send_id,s.account_id,s.chat_id,a.sender_epoch,a.attempt_id,
                'failure','not_attempted','{{\"reason\":\"route_rebound\"}}',
                unixepoch()*1000,unixepoch()*1000
         FROM whatsapp_sends s JOIN whatsapp_send_attempts a ON a.attempt_id=(
             SELECT attempt_id FROM whatsapp_send_attempts WHERE send_id=s.send_id
             ORDER BY attempt_number DESC LIMIT 1)
         WHERE s.state IN ('queued','retry_wait') AND s.automatic_reply_input_id IN ({inputs})"
    ))
    .bind(route.to_string())
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    Ok(sqlx::query(&format!(
        "UPDATE whatsapp_sends SET state='refused',retry_at_ms=NULL,
            updated_ms=max(updated_ms,unixepoch()*1000)
         WHERE state IN ('queued','retry_wait') AND automatic_reply_input_id IN ({inputs})"
    ))
    .bind(route.to_string())
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected())
}

impl Store {
    /// Bind the binding's stable route to this egress incarnation under the
    /// reviewed `fence` ([`whatsapp_egress_fence`]). See the module notes for
    /// when the grant and the queued sends carry over.
    pub async fn bind_whatsapp_egress_route(
        &self,
        credential: &str,
        conversation: &ConversationId,
        binding_id: &str,
        account: &str,
        fence: &str,
    ) -> Result<EgressRoute> {
        let c = self.context()?;
        c.require_whatsapp_egress()?;
        self.supervisor_credential(credential)?;
        if !valid_fence(fence)
            || account.is_empty()
            || account.len() > 512
            || account.chars().any(char::is_control)
        {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let route = super::whatsapp_egress_route_id(&c.owner, account, binding_id);
        let mut tx = self.begin_writer().await?;
        c.validate(&mut tx).await?;
        let owned: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id=? AND owner_id=?)",
        )
        .bind(conversation.to_string())
        .bind(c.owner.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if !owned {
            return Err(RuntimeStoreError::Fenced);
        }
        let row = sqlx::query(
            "SELECT owner_id,conversation_id,generation,permission_revision,enabled
             FROM automatic_reply_routes WHERE id=?",
        )
        .bind(route.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(row) = row else {
            sqlx::query("INSERT INTO automatic_reply_routes(id,owner_id,conversation_id,context_id,incarnation_id,account_scope,generation) VALUES(?,?,?,?,?,?,1)")
                .bind(route.to_string()).bind(c.owner.to_string()).bind(conversation.to_string())
                .bind(&c.id).bind(&c.incarnation).bind(account).execute(&mut *tx).await.map_err(db)?;
            tx.commit().await.map_err(db)?;
            return Ok(EgressRoute {
                producer: AutomaticReplyProducer::bound(
                    c.clone(),
                    conversation.clone(),
                    route,
                    1,
                    account.into(),
                ),
                carried: 0,
                refused: 0,
            });
        };
        if row.get::<&str, _>("owner_id") != c.owner.to_string()
            || row.get::<&str, _>("conversation_id") != conversation.to_string()
        {
            return Err(RuntimeStoreError::Conflict);
        }
        let old = RouteRow {
            generation: row.get("generation"),
            permission_revision: row.get("permission_revision"),
            enabled: row.get::<i64, _>("enabled") == 1,
        };
        let carry = granted_under(&mut tx, route, &old, fence).await?
            && core_owned(&mut tx, account).await?;
        let generation = old
            .generation
            .checked_add(1)
            .ok_or(RuntimeStoreError::Unavailable)?;
        let revision = old
            .permission_revision
            .checked_add(1)
            .ok_or(RuntimeStoreError::Unavailable)?;
        let moved = sqlx::query(
            "UPDATE automatic_reply_routes SET context_id=?,incarnation_id=?,account_scope=?,
                generation=?,enabled=0,permission_revision=?
             WHERE id=? AND generation=? AND permission_revision=?",
        )
        .bind(&c.id)
        .bind(&c.incarnation)
        .bind(account)
        .bind(generation)
        .bind(revision)
        .bind(route.to_string())
        .bind(old.generation)
        .bind(old.permission_revision)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
        if moved != 1 {
            return Err(RuntimeStoreError::Conflict);
        }
        let (carried, refused) = if carry {
            let granted =
                record_grant(&mut tx, conversation, route, generation, revision, fence).await?;
            sqlx::query(
                "UPDATE automatic_reply_inputs SET route_generation=?
                 WHERE route_id=? AND route_generation=? AND dormant=0",
            )
            .bind(generation)
            .bind(route.to_string())
            .bind(old.generation)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            let carried = sqlx::query(
                "UPDATE whatsapp_sends SET permission_revision=?
                 WHERE state IN ('queued','retry_wait') AND automatic_reply_input_id IN (
                     SELECT id FROM automatic_reply_inputs WHERE route_id=? AND route_generation=?)",
            )
            .bind(granted)
            .bind(route.to_string())
            .bind(generation)
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
            (carried, 0)
        } else {
            (0, refuse_route_sends(&mut tx, route).await?)
        };
        tx.commit().await.map_err(db)?;
        Ok(EgressRoute {
            producer: AutomaticReplyProducer::bound(
                c.clone(),
                conversation.clone(),
                route,
                generation,
                account.into(),
            ),
            carried,
            refused,
        })
    }

    /// The owner-approved cut's grant: enable the route of a bound manifest
    /// binding under `fence`, while Core owns its account and the binding is
    /// a member of the open export cut `cut_generation`. A repeat under the
    /// same fence and generation returns the recorded revision. A route whose
    /// grant under this fence no longer holds was revoked and is refused.
    pub async fn grant_whatsapp_egress_route(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        binding_id: &str,
        cut_generation: i64,
        fence: &str,
    ) -> Result<i64> {
        let c = self.context()?;
        c.require_whatsapp_egress()?;
        if !valid_fence(fence) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let mut tx = self.begin_writer().await?;
        super::super::automatic_reply::producer_in(self, &mut tx, credential, producer).await?;
        let account = producer.account_scope();
        if !core_owned(&mut tx, account).await? {
            return Err(RuntimeStoreError::Fenced);
        }
        let (owner, conversation) = producer.owner_conversation();
        let route = producer.route_id();
        let member = crate::whatsapp::egress::open_cut_member_in(
            &mut tx,
            account,
            cut_generation,
            binding_id,
        )
        .await?;
        if member.as_ref() != Some(&(owner.clone(), conversation.clone()))
            || route != super::whatsapp_egress_route_id(&c.owner, account, binding_id)
        {
            return Err(RuntimeStoreError::Fenced);
        }
        let row = sqlx::query(
            "SELECT generation,permission_revision,enabled FROM automatic_reply_routes WHERE id=?",
        )
        .bind(route.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let current = RouteRow {
            generation: row.get("generation"),
            permission_revision: row.get("permission_revision"),
            enabled: row.get::<i64, _>("enabled") == 1,
        };
        if granted_under(&mut tx, route, &current, fence).await? {
            return Ok(current.permission_revision);
        }
        let earlier: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM automatic_reply_permissions
             WHERE route_id=? AND substr(request_key,1,?)=?)",
        )
        .bind(route.to_string())
        .bind((GRANT_PREFIX.len() + fence.len() + 1) as i64)
        .bind(format!("{GRANT_PREFIX}{fence}:"))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if earlier {
            return Err(RuntimeStoreError::Fenced);
        }
        let conversation = ConversationId(conversation.parse().map_err(db)?);
        let revision = record_grant(
            &mut tx,
            &conversation,
            route,
            current.generation,
            current.permission_revision,
            fence,
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(revision)
    }
}
