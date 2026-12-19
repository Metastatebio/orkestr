//! Route switch for one physical WhatsApp account between the adapter route
//! and Core.
//!
//! A reviewed manifest enrolls every binding of the account in one transaction.
//! Enrollment leaves the adapter route in charge and keeps the transport account
//! disabled, so no leaf session can observe or send. The switch then moves the
//! account with a compare-and-swap on the sender owner. Switching to Core
//! enables the transport account under a fresh epoch. Switching back disables
//! it under a fresh epoch again, which fences any still-connected leaf session.
//! Each step uses the existing 0142/0143 tables and adds no schema.
use crate::{db, OwnerId, Store};
use orkestr_v2_application::{Result, StoreError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod tests;

pub const MANIFEST_FORMAT: &str = "orkestr-whatsapp-route-manifest-v1";
const MAX_BINDINGS: usize = 512;
const MAX_ALIASES: usize = 64;
const ZERO_EPOCH: &str = "0000000000000000000";

/// All enabled bindings of one account. Private host data; never committed.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouteManifest {
    pub format: String,
    pub account_id: String,
    /// Lowercase hexadecimal SHA-256 of the leaf client certificate's DER.
    pub peer_id: String,
    pub owner_id: String,
    pub bindings: Vec<ManifestBinding>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestBinding {
    pub binding_id: String,
    pub chat_id: String,
    pub chat_kind: ManifestChatKind,
    pub conversation_id: String,
    pub pending_limit: u16,
    pub attachments_enabled: bool,
    pub aliases: Vec<ManifestAlias>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManifestChatKind {
    Group,
    Direct,
}

impl ManifestChatKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Direct => "direct",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestAlias {
    pub sender_id: String,
    pub participant_id: String,
    pub role: ManifestRole,
    pub label: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManifestRole {
    Owner,
    Member,
}

impl ManifestRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Member => "member",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RouteOwner {
    Legacy,
    Core,
}

impl RouteOwner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Core => "core",
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct EnrollReceipt {
    pub manifest_sha256: String,
    pub bindings: usize,
    pub created: usize,
    pub unchanged: usize,
    pub aliases_created: usize,
}

/// A refusal leaves every row unchanged. `Conflict` errors mean another writer
/// moved the account first.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SwitchOutcome {
    Switched {
        owner: RouteOwner,
        transport_epoch: u64,
    },
    Unchanged {
        owner: RouteOwner,
    },
    Refused {
        reason: &'static str,
    },
}

/// Read-only counters for the cut, the probe and the reversal.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct RouteReport {
    pub account_id: String,
    pub owner: Option<String>,
    pub sender_state: Option<String>,
    pub sender_epoch: i64,
    pub peer_connected: bool,
    pub transport_enabled: bool,
    pub session_active: bool,
    pub session_epoch: String,
    pub bindings_enabled: i64,
    pub bindings_total: i64,
    pub ingress: BTreeMap<String, i64>,
    pub sends: BTreeMap<String, i64>,
    pub unresolved_attempts: i64,
    pub unmatched_acks: i64,
    pub legacy_reserved: i64,
}

impl RouteReport {
    /// Messages Core accepted but has not admitted yet. Reversal keeps them in
    /// Core custody; an operator reconciles them before deleting the route.
    pub fn ingress_unsettled(&self) -> i64 {
        ["reserved", "held"]
            .iter()
            .map(|state| self.ingress.get(*state).copied().unwrap_or(0))
            .sum()
    }

    /// Core sends that are queued, waiting or ambiguous. Legacy never sends them.
    pub fn sends_unsettled(&self) -> i64 {
        ["queued", "in_flight", "retry_wait", "terminal_unknown"]
            .iter()
            .map(|state| self.sends.get(*state).copied().unwrap_or(0))
            .sum()
    }
}

fn wire_id(value: &str) -> bool {
    (1..=256).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.chars().count() <= 64
        && label.trim() == label
        && !label.contains([':', '[', ']'])
        && !label.chars().any(char::is_control)
}

fn epoch_after(value: &str) -> Result<String> {
    let current: u64 = value.parse().map_err(|_| StoreError::Unavailable)?;
    let next = current.checked_add(1).ok_or(StoreError::Invalid)?;
    if next > 9_999_999_999_999_999_999 {
        return Err(StoreError::Invalid);
    }
    Ok(format!("{next:019}"))
}

impl RouteManifest {
    /// Reject malformed or internally inconsistent manifests before any write.
    pub fn validate(&self) -> Result<OwnerId> {
        let owner = OwnerId(crate::parse(self.owner_id.clone())?);
        if self.format != MANIFEST_FORMAT
            || !wire_id(&self.account_id)
            || self.peer_id.len() != 64
            || !self
                .peer_id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            || self.bindings.is_empty()
            || self.bindings.len() > MAX_BINDINGS
        {
            return Err(StoreError::Invalid);
        }
        let mut ids = BTreeSet::new();
        let mut chats = BTreeSet::new();
        for binding in &self.bindings {
            crate::parse(binding.conversation_id.clone())?;
            if !wire_id(&binding.binding_id)
                || !wire_id(&binding.chat_id)
                || !(1..=256).contains(&binding.pending_limit)
                || !ids.insert(binding.binding_id.as_str())
                || !chats.insert(binding.chat_id.as_str())
                || binding.aliases.is_empty()
                || binding.aliases.len() > MAX_ALIASES
            {
                return Err(StoreError::Invalid);
            }
            let mut senders = BTreeSet::new();
            let mut participants = BTreeMap::new();
            let mut owners = BTreeSet::new();
            for alias in &binding.aliases {
                if !wire_id(&alias.sender_id)
                    || !wire_id(&alias.participant_id)
                    || !valid_label(&alias.label)
                    || !senders.insert(alias.sender_id.as_str())
                {
                    return Err(StoreError::Invalid);
                }
                // One participant keeps one role and label across its aliases.
                let identity = (alias.role, alias.label.as_str());
                if *participants
                    .entry(alias.participant_id.as_str())
                    .or_insert(identity)
                    != identity
                {
                    return Err(StoreError::Invalid);
                }
                if alias.role == ManifestRole::Owner {
                    owners.insert(alias.participant_id.as_str());
                }
            }
            // Core intake needs exactly one owner participant per binding.
            if owners.len() != 1 {
                return Err(StoreError::Invalid);
            }
        }
        Ok(owner)
    }

    /// Stable digest over the normalized manifest for receipts and replay checks.
    pub fn digest(&self) -> String {
        let mut normalized = self.clone();
        normalized
            .bindings
            .sort_by(|a, b| a.binding_id.cmp(&b.binding_id));
        for binding in &mut normalized.bindings {
            binding
                .aliases
                .sort_by(|a, b| a.sender_id.cmp(&b.sender_id));
        }
        let bytes = serde_json::to_vec(&normalized).unwrap_or_default();
        format!("{:x}", Sha256::digest(bytes))
    }
}

impl Store {
    /// Enroll every binding of the manifest at once. A replay of the same rows
    /// changes nothing; any difference to an existing row refuses the whole
    /// manifest. A new account starts with Legacy as owner and transport disabled.
    pub async fn enroll_whatsapp_route(&self, manifest: &RouteManifest) -> Result<EnrollReceipt> {
        let owner = manifest.validate()?;
        let owner = owner.to_string();
        let account = manifest.account_id.as_str();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let transport: Option<String> = sqlx::query_scalar(
            "SELECT peer_id FROM whatsapp_transport_accounts WHERE account_id=?",
        )
        .bind(account)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        match transport {
            Some(peer) if peer != manifest.peer_id => return Err(StoreError::Conflict),
            Some(_) => {}
            None => {
                sqlx::query(
                    "INSERT INTO whatsapp_transport_accounts(account_id,peer_id,enabled) VALUES(?,?,0)",
                )
                .bind(account)
                .bind(&manifest.peer_id)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            }
        }
        sqlx::query(
            "INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state)
             VALUES(?,0,'legacy','inactive') ON CONFLICT(account_id) DO NOTHING",
        )
        .bind(account)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let (mut created, mut unchanged, mut aliases_created) = (0, 0, 0);
        for binding in &manifest.bindings {
            if enroll_binding(&mut tx, account, &owner, binding).await? {
                created += 1;
            } else {
                unchanged += 1;
            }
            aliases_created += enroll_aliases(&mut tx, binding).await?;
            enroll_egress(&mut tx, account, &owner, binding).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(EnrollReceipt {
            manifest_sha256: manifest.digest(),
            bindings: manifest.bindings.len(),
            created,
            unchanged,
            aliases_created,
        })
    }

    /// Move the account from `from` to `to` in one transaction. Exactly one of
    /// several concurrent callers performs a given move; the others observe the
    /// new owner and return `Unchanged` or `Conflict`.
    pub async fn switch_whatsapp_route(
        &self,
        account_id: &str,
        from: RouteOwner,
        to: RouteOwner,
    ) -> Result<SwitchOutcome> {
        if !wire_id(account_id) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let row = sqlx::query(
            "SELECT s.owner_kind,s.peer_grant_id,t.session_epoch FROM whatsapp_sender_accounts s
             JOIN whatsapp_transport_accounts t USING(account_id) WHERE s.account_id=?",
        )
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(StoreError::NotFound)?;
        let current = match row.get::<&str, _>("owner_kind") {
            "legacy" => RouteOwner::Legacy,
            "core" => RouteOwner::Core,
            _ => return Ok(SwitchOutcome::Refused { reason: "disabled" }),
        };
        if current == to {
            return Ok(SwitchOutcome::Unchanged { owner: to });
        }
        if current != from || from == to {
            return Err(StoreError::Conflict);
        }
        if row.get::<Option<String>, _>("peer_grant_id").is_some() {
            return Ok(SwitchOutcome::Refused {
                reason: "peer_connected",
            });
        }
        if let Some(reason) = precondition(&mut tx, account_id, to).await? {
            return Ok(SwitchOutcome::Refused { reason });
        }
        let epoch = epoch_after(row.get::<&str, _>("session_epoch"))?;
        let moved = sqlx::query(
            "UPDATE whatsapp_sender_accounts SET owner_kind=?,state='inactive'
             WHERE account_id=? AND owner_kind=? AND peer_grant_id IS NULL",
        )
        .bind(to.as_str())
        .bind(account_id)
        .bind(from.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
        if moved != 1 {
            return Err(StoreError::Conflict);
        }
        // A fresh epoch fences every earlier session in both directions.
        sqlx::query(
            "UPDATE whatsapp_transport_accounts SET enabled=?,session_active=0,session_epoch=?
             WHERE account_id=?",
        )
        .bind(to == RouteOwner::Core)
        .bind(&epoch)
        .bind(account_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(SwitchOutcome::Switched {
            owner: to,
            transport_epoch: epoch.parse().map_err(|_| StoreError::Unavailable)?,
        })
    }

    /// A starting Core process cannot still own the previous process's sender
    /// peer. Retire a persisted grant so its in-flight attempts become unknown.
    pub async fn retire_stale_whatsapp_sender(&self, account_id: &str) -> Result<bool> {
        let row: Option<(Option<String>, i64)> = sqlx::query_as(
            "SELECT peer_grant_id,epoch FROM whatsapp_sender_accounts WHERE account_id=?",
        )
        .bind(account_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        let Some((Some(grant_id), epoch)) = row else {
            return Ok(false);
        };
        let peer = crate::whatsapp::egress::SenderPeer {
            account_id: account_id.to_owned(),
            grant_id,
            epoch,
        };
        self.retire_whatsapp_sender(&peer)
            .await
            .map_err(|error| match error {
                orkestr_v2_application::runtime::RuntimeStoreError::Fenced => StoreError::Conflict,
                _ => StoreError::Unavailable,
            })?;
        Ok(true)
    }

    /// Owner and binding of every enabled ingress binding for the account,
    /// for the drain that follows a switch to Core.
    pub async fn whatsapp_route_bindings(
        &self,
        account_id: &str,
    ) -> Result<Vec<(OwnerId, String)>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT owner_id,binding_id FROM whatsapp_ingress_bindings
             WHERE account_id=? AND state='enabled' ORDER BY binding_id",
        )
        .bind(account_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|(owner, binding)| Ok((OwnerId(crate::parse(owner)?), binding)))
            .collect()
    }

    pub async fn whatsapp_route_report(&self, account_id: &str) -> Result<RouteReport> {
        let mut report = RouteReport {
            account_id: account_id.to_owned(),
            session_epoch: ZERO_EPOCH.to_owned(),
            ..RouteReport::default()
        };
        let mut tx = self.pool.begin().await.map_err(db)?;
        if let Some(row) = sqlx::query(
            "SELECT owner_kind,state,epoch,peer_grant_id FROM whatsapp_sender_accounts WHERE account_id=?",
        )
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        {
            report.owner = Some(row.get("owner_kind"));
            report.sender_state = Some(row.get("state"));
            report.sender_epoch = row.get("epoch");
            report.peer_connected = row.get::<Option<String>, _>("peer_grant_id").is_some();
        }
        if let Some(row) = sqlx::query(
            "SELECT enabled,session_active,session_epoch FROM whatsapp_transport_accounts WHERE account_id=?",
        )
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        {
            report.transport_enabled = row.get("enabled");
            report.session_active = row.get("session_active");
            report.session_epoch = row.get("session_epoch");
        }
        (report.bindings_total, report.bindings_enabled) = sqlx::query_as(
            "SELECT count(*),coalesce(sum(state='enabled'),0) FROM whatsapp_ingress_bindings WHERE account_id=?",
        )
        .bind(account_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        report.ingress = counts(
            &mut tx,
            "SELECT e.state,count(*) FROM whatsapp_ingress_events e
             JOIN whatsapp_ingress_bindings b USING(binding_id) WHERE b.account_id=? GROUP BY e.state",
            account_id,
        )
        .await?;
        report.sends = counts(
            &mut tx,
            "SELECT state,count(*) FROM whatsapp_sends WHERE account_id=? GROUP BY state",
            account_id,
        )
        .await?;
        report.unresolved_attempts = scalar(
            &mut tx,
            "SELECT count(*) FROM whatsapp_send_attempts WHERE account_id=? AND state IN ('in_flight','unknown')",
            account_id,
        )
        .await?;
        report.unmatched_acks = scalar(
            &mut tx,
            "SELECT count(*) FROM whatsapp_send_evidence WHERE account_id=? AND attempt_id IS NULL",
            account_id,
        )
        .await?;
        report.legacy_reserved = scalar(
            &mut tx,
            "SELECT count(*) FROM automatic_reply_sends WHERE account_scope=? AND state='reserved'",
            account_id,
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(report)
    }
}

/// Returns `true` when the binding was created now.
async fn enroll_binding(
    tx: &mut SqliteConnection,
    account: &str,
    owner: &str,
    binding: &ManifestBinding,
) -> Result<bool> {
    let existing = sqlx::query(
        "SELECT account_id,chat_id,chat_kind,owner_id,conversation_id,state,pending_limit,attachments_enabled
         FROM whatsapp_ingress_bindings WHERE binding_id=?",
    )
    .bind(&binding.binding_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(row) = existing {
        let same = row.get::<&str, _>("account_id") == account
            && row.get::<&str, _>("chat_id") == binding.chat_id
            && row.get::<&str, _>("chat_kind") == binding.chat_kind.as_str()
            && row.get::<&str, _>("owner_id") == owner
            && row.get::<&str, _>("conversation_id") == binding.conversation_id
            && row.get::<&str, _>("state") == "enabled"
            && row.get::<i64, _>("pending_limit") == i64::from(binding.pending_limit)
            && row.get::<bool, _>("attachments_enabled") == binding.attachments_enabled;
        return if same {
            Ok(false)
        } else {
            Err(StoreError::Conflict)
        };
    }
    let inserted = sqlx::query(
        "INSERT INTO whatsapp_ingress_bindings
         (binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id,state,pending_limit,
          attachments_enabled,read_receipts_enabled)
         SELECT ?,?,?,?,?,?,'enabled',?,?,0 FROM conversations c WHERE c.id=? AND c.owner_id=?",
    )
    .bind(&binding.binding_id)
    .bind(account)
    .bind(&binding.chat_id)
    .bind(binding.chat_kind.as_str())
    .bind(owner)
    .bind(&binding.conversation_id)
    .bind(binding.pending_limit)
    .bind(binding.attachments_enabled)
    .bind(&binding.conversation_id)
    .bind(owner)
    .execute(&mut *tx)
    .await
    .map_err(unique_conflict)?
    .rows_affected();
    if inserted != 1 {
        return Err(StoreError::NotFound);
    }
    Ok(true)
}

async fn enroll_aliases(tx: &mut SqliteConnection, binding: &ManifestBinding) -> Result<usize> {
    let mut created = 0;
    for alias in &binding.aliases {
        let existing = sqlx::query(
            "SELECT participant_id,role,label,active FROM whatsapp_ingress_aliases
             WHERE binding_id=? AND sender_id=?",
        )
        .bind(&binding.binding_id)
        .bind(&alias.sender_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if let Some(row) = existing {
            if row.get::<&str, _>("participant_id") != alias.participant_id
                || row.get::<&str, _>("role") != alias.role.as_str()
                || row.get::<&str, _>("label") != alias.label
                || !row.get::<bool, _>("active")
            {
                return Err(StoreError::Conflict);
            }
            continue;
        }
        sqlx::query(
            "INSERT INTO whatsapp_ingress_aliases(binding_id,sender_id,participant_id,role,label)
             VALUES(?,?,?,?,?)",
        )
        .bind(&binding.binding_id)
        .bind(&alias.sender_id)
        .bind(&alias.participant_id)
        .bind(alias.role.as_str())
        .bind(&alias.label)
        .execute(&mut *tx)
        .await
        .map_err(unique_conflict)?;
        created += 1;
    }
    // A participant already enrolled under another role or label, or a second
    // owner from an earlier enrollment, refuses the manifest.
    let conflicting: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_aliases a JOIN whatsapp_ingress_aliases b
           ON a.binding_id=b.binding_id AND a.rowid<b.rowid AND a.active=1 AND b.active=1
           WHERE a.binding_id=? AND (
             (a.participant_id=b.participant_id AND (a.role<>b.role OR a.label<>b.label)) OR
             (a.participant_id<>b.participant_id AND a.role='owner' AND b.role='owner')))",
    )
    .bind(&binding.binding_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if conflicting {
        return Err(StoreError::Conflict);
    }
    Ok(created)
}

async fn enroll_egress(
    tx: &mut SqliteConnection,
    account: &str,
    owner: &str,
    binding: &ManifestBinding,
) -> Result<()> {
    let generation: i64 = sqlx::query_scalar(
        "SELECT grant_generation FROM whatsapp_ingress_bindings WHERE binding_id=?",
    )
    .bind(&binding.binding_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let existing = sqlx::query("SELECT * FROM whatsapp_egress_bindings WHERE binding_id=?")
        .bind(&binding.binding_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
    if let Some(row) = existing {
        let same = row.get::<&str, _>("owner_id") == owner
            && row.get::<&str, _>("conversation_id") == binding.conversation_id
            && row.get::<&str, _>("account_id") == account
            && row.get::<&str, _>("chat_id") == binding.chat_id
            && row.get::<&str, _>("chat_kind") == binding.chat_kind.as_str()
            && row.get::<i64, _>("generation") == generation
            && row.get::<bool, _>("enabled");
        return if same {
            Ok(())
        } else {
            Err(StoreError::Conflict)
        };
    }
    sqlx::query(
        "INSERT INTO whatsapp_egress_bindings(binding_id,owner_id,conversation_id,account_id,
            chat_id,chat_kind,generation,enabled)
         VALUES(?,?,?,?,?,?,?,1)",
    )
    .bind(&binding.binding_id)
    .bind(owner)
    .bind(&binding.conversation_id)
    .bind(account)
    .bind(&binding.chat_id)
    .bind(binding.chat_kind.as_str())
    .bind(generation)
    .execute(&mut *tx)
    .await
    .map_err(unique_conflict)?;
    Ok(())
}

/// The reason a move must not happen now, if any.
async fn precondition(
    tx: &mut SqliteConnection,
    account: &str,
    to: RouteOwner,
) -> Result<Option<&'static str>> {
    match to {
        RouteOwner::Core => {
            // Legacy may be about to write these bytes. Wait for its outcome.
            if scalar(
                tx,
                "SELECT count(*) FROM automatic_reply_sends WHERE account_scope=? AND state='reserved'",
                account,
            )
            .await?
                > 0
            {
                return Ok(Some("legacy_in_flight"));
            }
            let routable = scalar(
                tx,
                "SELECT count(*) FROM whatsapp_ingress_bindings i
                 JOIN whatsapp_egress_bindings e USING(binding_id)
                 WHERE i.account_id=? AND i.state='enabled' AND e.enabled=1
                   AND e.generation=i.grant_generation AND e.account_id=i.account_id
                   AND e.chat_id=i.chat_id AND e.chat_kind=i.chat_kind
                   AND e.owner_id=i.owner_id AND e.conversation_id=i.conversation_id
                   AND EXISTS(SELECT 1 FROM whatsapp_ingress_aliases a
                              WHERE a.binding_id=i.binding_id AND a.role='owner' AND a.active=1)",
                account,
            )
            .await?;
            let enabled = scalar(
                tx,
                "SELECT count(*) FROM whatsapp_ingress_bindings WHERE account_id=? AND state='enabled'",
                account,
            )
            .await?;
            if routable == 0 || routable != enabled {
                return Ok(Some("bindings_incomplete"));
            }
        }
        RouteOwner::Legacy => {
            // Retiring the peer turns in-flight attempts into unknown ones.
            if scalar(
                tx,
                "SELECT count(*) FROM whatsapp_send_attempts WHERE account_id=? AND state='in_flight'",
                account,
            )
            .await?
                > 0
            {
                return Ok(Some("attempts_in_flight"));
            }
        }
    }
    Ok(None)
}

async fn scalar(tx: &mut SqliteConnection, sql: &str, account: &str) -> Result<i64> {
    sqlx::query_scalar(sql)
        .bind(account)
        .fetch_one(tx)
        .await
        .map_err(db)
}

async fn counts(
    tx: &mut SqliteConnection,
    sql: &str,
    account: &str,
) -> Result<BTreeMap<String, i64>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(sql)
        .bind(account)
        .fetch_all(tx)
        .await
        .map_err(db)?;
    Ok(rows.into_iter().collect())
}

fn unique_conflict(error: sqlx::Error) -> StoreError {
    if error
        .as_database_error()
        .is_some_and(|error| error.is_unique_violation() || error.is_foreign_key_violation())
    {
        return StoreError::Conflict;
    }
    db(error)
}
