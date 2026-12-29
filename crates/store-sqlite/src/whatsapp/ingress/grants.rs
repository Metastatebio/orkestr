use super::*;
use crate::whatsapp::{egress::SenderPeer, switch::owner::retire_stale_sender};

pub struct AccountGrant<'a> {
    pub account_id: &'a str,
    pub peer_id: &'a str,
    pub enabled: bool,
}

pub struct BindingGrant<'a> {
    pub scope: BindingScope<'a>,
    pub account_id: &'a str,
    pub owner: &'a OwnerId,
    pub conversation: &'a ConversationId,
    pub pending_limit: u16,
    pub attachments_enabled: bool,
    pub read_receipts_enabled: bool,
}

pub struct AliasGrant<'a> {
    pub sender_id: &'a str,
    pub participant_id: &'a str,
    pub role: AuthorRole,
    pub label: &'a str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BindingState {
    Enabled,
    Paused,
    Revoked,
}

impl BindingState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Paused => "paused",
            Self::Revoked => "revoked",
        }
    }
}

impl Store {
    /// Apply a local Core account grant. Disabling it also fences old epochs.
    pub async fn grant_whatsapp_account(&self, grant: &AccountGrant<'_>) -> Result<()> {
        if !wire_id(grant.account_id) || !wire_id(grant.peer_id) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let existing: Option<(String, String, bool)> = sqlx::query_as(
            "SELECT peer_id,session_epoch,enabled FROM whatsapp_transport_accounts WHERE account_id=?",
        )
        .bind(grant.account_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if let Some((peer, epoch, enabled)) = existing {
            if peer != grant.peer_id {
                return Err(StoreError::Conflict);
            }
            if enabled != grant.enabled {
                sqlx::query(
                    "UPDATE whatsapp_transport_accounts SET enabled=?,session_epoch=?,session_active=0 WHERE account_id=?",
                )
                .bind(grant.enabled)
                .bind(next(&epoch)?)
                .bind(grant.account_id)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            }
        } else {
            sqlx::query(
                "INSERT INTO whatsapp_transport_accounts(account_id,peer_id,enabled) VALUES(?,?,?)",
            )
            .bind(grant.account_id)
            .bind(grant.peer_id)
            .bind(grant.enabled)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }

    /// Issue a new fence for an authenticated peer. Core owns epoch allocation.
    pub async fn begin_whatsapp_session(&self, peer_id: &str, account_id: &str) -> Result<u64> {
        self.begin_whatsapp_session_inner(peer_id, account_id, false)
            .await
    }

    /// The local leaf shares one fence for inbound events and send evidence.
    pub async fn begin_whatsapp_leaf_session(
        &self,
        peer_id: &str,
        account_id: &str,
    ) -> Result<u64> {
        self.begin_whatsapp_session_inner(peer_id, account_id, true)
            .await
    }

    async fn begin_whatsapp_session_inner(
        &self,
        peer_id: &str,
        account_id: &str,
        leaf: bool,
    ) -> Result<u64> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let previous: String = sqlx::query_scalar(
            "SELECT session_epoch FROM whatsapp_transport_accounts WHERE account_id=? AND peer_id=? AND enabled=1",
        )
        .bind(account_id)
        .bind(peer_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(StoreError::NotFound)?;
        let epoch = next(&previous)?;
        let sender = leaf && sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_sender_accounts WHERE account_id=? AND owner_kind='core')",
        ).bind(account_id).fetch_one(&mut *tx).await.map_err(db)?;
        if sender {
            retire_stale_sender(&mut tx, account_id).await?;
        }
        sqlx::query("UPDATE whatsapp_transport_accounts SET session_epoch=?,session_active=1 WHERE account_id=?")
            .bind(&epoch)
            .bind(account_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let epoch = counter(&epoch)?;
        if sender {
            let epoch = i64::try_from(epoch).map_err(|_| StoreError::Unavailable)?;
            crate::whatsapp::egress::install_sender(
                &mut tx,
                &SenderPeer {
                    account_id: account_id.to_owned(),
                    grant_id: peer_id.to_owned(),
                    epoch,
                },
            )
            .await
            .map_err(|_| StoreError::Unavailable)?;
        }
        tx.commit().await.map_err(db)?;
        Ok(epoch)
    }

    /// Create a paused binding. Its physical scope and Core destination are immutable.
    pub async fn grant_whatsapp_binding(&self, grant: &BindingGrant<'_>) -> Result<()> {
        let scope = &grant.scope;
        if ![scope.binding_id, scope.chat_id, grant.account_id]
            .into_iter()
            .all(wire_id)
            || !(1..=256).contains(&grant.pending_limit)
        {
            return Err(StoreError::Invalid);
        }
        let found = sqlx::query(
            "INSERT INTO whatsapp_ingress_bindings
             (binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id,pending_limit,
              attachments_enabled,read_receipts_enabled)
             SELECT ?,a.account_id,?,?,?,?,?,?,? FROM whatsapp_transport_accounts a
             JOIN conversations c ON c.id=? AND c.owner_id=?
             WHERE a.account_id=?
             ON CONFLICT DO NOTHING",
        )
        .bind(scope.binding_id)
        .bind(scope.chat_id)
        .bind(scope.chat_kind.as_str())
        .bind(grant.owner.to_string())
        .bind(grant.conversation.to_string())
        .bind(grant.pending_limit)
        .bind(grant.attachments_enabled)
        .bind(grant.read_receipts_enabled)
        .bind(grant.conversation.to_string())
        .bind(grant.owner.to_string())
        .bind(grant.account_id)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        if found.rows_affected() == 1 {
            return Ok(());
        }
        Err(StoreError::Conflict)
    }

    /// Enroll an authenticated sender alias for a previously reviewed participant.
    pub async fn grant_whatsapp_alias(
        &self,
        owner: &OwnerId,
        binding_id: &str,
        grant: &AliasGrant<'_>,
    ) -> Result<()> {
        if !wire_id(grant.sender_id)
            || !wire_id(grant.participant_id)
            || grant.label.is_empty()
            || grant.label.chars().count() > 64
            || grant.label.trim() != grant.label
            || grant.label.contains([':', '[', ']'])
            || grant.label.chars().any(char::is_control)
        {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        check_binding_owner(&mut tx, owner, binding_id).await?;
        insert_alias(&mut tx, binding_id, grant).await?;
        tx.commit().await.map_err(db)
    }

    /// Whether `sender_id` is an active sender of the enabled group binding.
    /// WhatsApp names a group sender by a private ID, and `phone_id` is the
    /// number WhatsApp gives for it. An unknown private ID is granted to the
    /// participant whose active alias in this binding is exactly that number,
    /// with the same role and label. No other participant gains access, and a
    /// revoked sender stays revoked.
    pub async fn match_whatsapp_sender(
        &self,
        session: &Session<'_>,
        scope: &BindingScope<'_>,
        sender_id: &str,
        phone_id: Option<&str>,
    ) -> Result<bool> {
        if scope.chat_kind != ChatKind::Group
            || !wire_id(sender_id)
            || phone_id.is_some_and(|phone| !wire_id(phone))
        {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        verify_session(&mut tx, session).await?;
        let known: Option<bool> = sqlx::query_scalar(
            "SELECT active FROM whatsapp_ingress_aliases WHERE binding_id=? AND sender_id=?",
        )
        .bind(scope.binding_id)
        .bind(sender_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if let Some(active) = known {
            return Ok(active);
        }
        let Some(phone) =
            phone_id.filter(|phone| sender_id.ends_with("@lid") && phone.ends_with("@c.us"))
        else {
            return Ok(false);
        };
        let member: Option<(String, String, String)> = sqlx::query_as(
            "SELECT a.participant_id,a.role,a.label FROM whatsapp_ingress_aliases a
             JOIN whatsapp_ingress_bindings b ON b.binding_id=a.binding_id
             WHERE b.binding_id=? AND b.account_id=? AND b.chat_id=? AND b.chat_kind='group'
               AND b.state='enabled' AND a.sender_id=? AND a.active=1",
        )
        .bind(scope.binding_id)
        .bind(session.account_id)
        .bind(scope.chat_id)
        .bind(phone)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some((participant, role, label)) = member else {
            return Ok(false);
        };
        let grant = AliasGrant {
            sender_id,
            participant_id: &participant,
            role: if role == AuthorRole::Owner.as_str() {
                AuthorRole::Owner
            } else {
                AuthorRole::Member
            },
            label: &label,
        };
        match insert_alias(&mut tx, scope.binding_id, &grant).await {
            Ok(()) => {}
            // The participant's rows disagree on role or label: a person decides.
            Err(StoreError::Conflict) => return Ok(false),
            Err(error) => return Err(error),
        }
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    pub async fn revoke_whatsapp_alias(
        &self,
        owner: &OwnerId,
        binding_id: &str,
        sender_id: &str,
    ) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        check_binding_owner(&mut tx, owner, binding_id).await?;
        let changed = sqlx::query(
            "UPDATE whatsapp_ingress_aliases SET active=0 WHERE binding_id=? AND sender_id=? AND active=1",
        )
        .bind(binding_id)
        .bind(sender_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if changed.rows_affected() > 0 {
            sqlx::query("UPDATE whatsapp_ingress_bindings SET grant_generation=grant_generation+1 WHERE binding_id=?")
                .bind(binding_id)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }

    pub async fn set_whatsapp_intake(
        &self,
        owner: &OwnerId,
        binding_id: &str,
        state: BindingState,
        held: bool,
    ) -> Result<()> {
        let owner = owner.to_string();
        let updated = sqlx::query(
            "UPDATE whatsapp_ingress_bindings SET state=?,intake_held=?,
                grant_generation=grant_generation+(?='revoked')
             WHERE binding_id=? AND owner_id=? AND state<>'revoked'
             AND (?<>'enabled' OR EXISTS(
                 SELECT 1 FROM whatsapp_ingress_aliases a
                 WHERE a.binding_id=whatsapp_ingress_bindings.binding_id AND a.role='owner' AND a.active=1))",
        )
        .bind(state.as_str())
        .bind(held)
        .bind(state.as_str())
        .bind(binding_id)
        .bind(owner)
        .bind(state.as_str())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        if updated.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }
}

async fn check_binding_owner(
    tx: &mut sqlx::SqliteConnection,
    owner: &OwnerId,
    binding_id: &str,
) -> Result<()> {
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings
         WHERE binding_id=? AND owner_id=? AND state<>'revoked')",
    )
    .bind(binding_id)
    .bind(owner.to_string())
    .fetch_one(tx)
    .await
    .map_err(db)?;
    if !valid {
        return Err(StoreError::NotFound);
    }
    Ok(())
}

async fn insert_alias(
    tx: &mut sqlx::SqliteConnection,
    binding_id: &str,
    grant: &AliasGrant<'_>,
) -> Result<()> {
    let conflicting: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_aliases WHERE binding_id=? AND (
            (participant_id=? AND (role<>? OR label<>?)) OR
            (participant_id<>? AND role='owner' AND ?='owner'))) ",
    )
    .bind(binding_id)
    .bind(grant.participant_id)
    .bind(grant.role.as_str())
    .bind(grant.label)
    .bind(grant.participant_id)
    .bind(grant.role.as_str())
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if conflicting {
        return Err(StoreError::Conflict);
    }
    let row = sqlx::query(
        "INSERT INTO whatsapp_ingress_aliases(binding_id,sender_id,participant_id,role,label)
         VALUES(?,?,?,?,?)
         ON CONFLICT(binding_id,sender_id) DO NOTHING",
    )
    .bind(binding_id)
    .bind(grant.sender_id)
    .bind(grant.participant_id)
    .bind(grant.role.as_str())
    .bind(grant.label)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if row.rows_affected() == 0 {
        return Err(StoreError::Conflict);
    }
    Ok(())
}
