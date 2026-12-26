use super::{sender::current_peer, *};
use serde::{Deserialize, Serialize};

/// Audience values come from the full, reviewed adapter binding. An ingress
/// alias list loses participants with role "none".
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EgressSettings {
    pub owner_only_verified: bool,
    pub has_listed_participants: bool,
    pub progress_updates: bool,
    pub deep_heartbeat: bool,
    pub work_notices: bool,
    #[serde(default)]
    pub presentation: EgressPresentation,
}

/// Presentation values imported from the reviewed binding and relay group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EgressPresentation {
    pub deep_updates: Option<bool>,
    pub local_reply_mirror: bool,
    pub connected_assistant_label: Option<String>,
    pub goal_footer_default: bool,
    pub reply_prefix: Option<String>,
    pub max_reply_chars: Option<i64>,
    pub append_debug_footer: bool,
    pub footer_suppressed: bool,
    pub acknowledgement: Option<serde_json::Value>,
    pub switched_sequence: i64,
    pub switched_ms: i64,
}

impl Default for EgressPresentation {
    fn default() -> Self {
        Self {
            deep_updates: None,
            local_reply_mirror: true,
            connected_assistant_label: None,
            goal_footer_default: false,
            reply_prefix: None,
            max_reply_chars: None,
            append_debug_footer: true,
            footer_suppressed: false,
            acknowledgement: None,
            switched_sequence: 0,
            switched_ms: 0,
        }
    }
}

impl EgressPresentation {
    pub(crate) fn valid(&self) -> bool {
        self.connected_assistant_label
            .as_ref()
            .is_none_or(|value| (1..=40).contains(&value.chars().count()))
            && self
                .reply_prefix
                .as_ref()
                .is_none_or(|value| value.len() <= 64)
            && self
                .max_reply_chars
                .is_none_or(|value| (1000..=60000).contains(&value))
            && self
                .acknowledgement
                .as_ref()
                .is_none_or(|value| value.is_object() && value.to_string().len() <= 4096)
            && self.switched_sequence >= 0
            && self.switched_ms >= 0
    }
}

impl EgressSettings {
    pub fn from_reviewed_adapter(binding: &serde_json::Value, work_notices: bool) -> Result<Self> {
        let binding = binding.as_object().ok_or(RuntimeStoreError::InvalidInput)?;
        let flag = |name, default| match binding.get(name) {
            None => Ok(default),
            Some(value) => value.as_bool().ok_or(RuntimeStoreError::InvalidInput),
        };
        Ok(Self {
            owner_only_verified: flag("owner_only_verified", false)?,
            has_listed_participants: match binding.get("participants") {
                None => false,
                Some(value) => !value
                    .as_array()
                    .ok_or(RuntimeStoreError::InvalidInput)?
                    .is_empty(),
            },
            progress_updates: flag("progress_updates", false)?,
            deep_heartbeat: flag("deep_heartbeat", true)?,
            work_notices,
            presentation: EgressPresentation::default(),
        })
    }

    pub fn owner_only(&self) -> bool {
        self.owner_only_verified && !self.has_listed_participants
    }

    pub fn admits_work_notice(&self) -> bool {
        self.owner_only() && self.work_notices && self.progress_updates && self.deep_heartbeat
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressPolicy {
    pub revision: i64,
    pub settings: EgressSettings,
}

impl EgressPolicy {
    pub fn shared() -> Self {
        Self {
            revision: 0,
            settings: EgressSettings::default(),
        }
    }
}

/// A successful read from the authenticated leaf, scoped to its exact peer
/// and group. The caller supplies normalized membership and owner accounts.
pub struct LeafMembership<'a> {
    pub peer: &'a SenderPeer,
    pub chat_id: &'a str,
    pub members: &'a [String],
    pub owner_accounts: &'a [String],
}

#[derive(Debug, PartialEq, Eq)]
pub enum PolicyUpdate {
    Applied(i64),
    MembershipDiscrepancy,
}

/// Use the switch's writer transaction after it creates the exact binding.
/// The reviewed selector binds to the two booleans as well as the raw selector.
pub async fn enroll_whatsapp_egress_policy_in(
    tx: &mut SqliteConnection,
    route: &SendScope,
    generation: i64,
    settings: &EgressSettings,
    selector_digest: &str,
) -> Result<i64> {
    if !valid_digest(selector_digest) || !settings.presentation.valid() {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let binding = binding_in(tx, route).await?;
    if binding.get::<i64, _>("generation") != generation {
        return Err(RuntimeStoreError::Fenced);
    }
    let reviewed = canonical_digest(&(1, selector_digest, settings))?;
    let old = sqlx::query("SELECT * FROM whatsapp_egress_policies WHERE binding_id=?")
        .bind(&route.binding_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
    let revision = if let Some(old) = old {
        if old.get::<i64, _>("binding_generation") >= generation {
            if old.get::<i64, _>("binding_generation") == generation
                && old.get::<&str, _>("reviewed_selector_digest") == reviewed
                && policy(&old)?.settings == *settings
            {
                return Ok(policy(&old)?.revision);
            }
            return Err(RuntimeStoreError::Conflict);
        }
        next_revision(old.get("revision"))?
    } else {
        1
    };
    write_policy(tx, &binding, revision, settings, &reviewed).await?;
    Ok(revision)
}

/// Re-enroll a policy with a new switch point when Core takes a binding over
/// again: the next revision, in the switch's writer transaction. Queued sends
/// of the binding are refused like on any policy write.
///
/// `selector_digest` is the manifest's reviewed selector for a policy that
/// enrollment wrote. `None` re-writes an owner's own edit unchanged except for
/// the switch point, and keeps it recognizable as the owner's.
pub(crate) async fn restart_whatsapp_egress_policy_in(
    tx: &mut SqliteConnection,
    route: &SendScope,
    settings: &EgressSettings,
    selector_digest: Option<&str>,
) -> Result<i64> {
    if selector_digest.is_some_and(|digest| !valid_digest(digest)) || !settings.presentation.valid()
    {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let binding = binding_in(tx, route).await?;
    let current = policy_in(tx, &binding).await?;
    if current.revision == 0 {
        return Err(RuntimeStoreError::Fenced);
    }
    let revision = next_revision(current.revision)?;
    let reviewed = match selector_digest {
        Some(selector) => canonical_digest(&(1, selector, settings))?,
        None => owner_policy_digest(route, binding.get("generation"), settings)?,
    };
    write_policy(tx, &binding, revision, settings, &reviewed).await?;
    Ok(revision)
}

/// The stored policy of a binding, the digest it was reviewed under and
/// whether it is the owner's own edit.
pub(crate) struct StoredPolicy {
    pub policy: EgressPolicy,
    pub reviewed: Option<String>,
    /// Written by `update_whatsapp_egress_policy` (or kept from it across a
    /// re-cut) rather than by manifest enrollment. The two write different
    /// reviewed digests: the owner's covers the route and generation, the
    /// manifest's covers the selector.
    pub owner_edited: bool,
}

/// The stored policy of the binding's current generation.
pub(crate) async fn whatsapp_egress_policy_in(
    tx: &mut SqliteConnection,
    route: &SendScope,
) -> Result<StoredPolicy> {
    let binding = binding_in(tx, route).await?;
    let policy = policy_in(tx, &binding).await?;
    let generation: i64 = binding.get("generation");
    let reviewed: Option<String> = sqlx::query_scalar(
        "SELECT reviewed_selector_digest FROM whatsapp_egress_policies
         WHERE binding_id=? AND binding_generation=?",
    )
    .bind(&route.binding_id)
    .bind(generation)
    .fetch_optional(tx)
    .await
    .map_err(db)?;
    let owner_edited = policy.revision > 0
        && reviewed.as_deref()
            == Some(owner_policy_digest(route, generation, &policy.settings)?.as_str());
    Ok(StoredPolicy {
        policy,
        reviewed,
        owner_edited,
    })
}

/// The digest `enroll_whatsapp_egress_policy_in` stores for a reviewed policy.
pub(crate) fn reviewed_policy_digest(
    selector_digest: &str,
    settings: &EgressSettings,
) -> Result<String> {
    canonical_digest(&(1, selector_digest, settings))
}

/// The digest `update_whatsapp_egress_policy` stores for an owner's edit.
fn owner_policy_digest(
    route: &SendScope,
    generation: i64,
    settings: &EgressSettings,
) -> Result<String> {
    canonical_digest(&(1, route, generation, settings))
}

impl Store {
    /// Invalid or absent projection falls back to the shared audience.
    pub async fn whatsapp_egress_policy(&self, route: &SendScope) -> Result<EgressPolicy> {
        let mut connection = self.pool.acquire().await.map_err(db)?;
        let binding = binding_in(&mut connection, route).await?;
        policy_in(&mut connection, &binding).await
    }

    pub async fn update_whatsapp_egress_policy(
        &self,
        browser: &str,
        route: &SendScope,
        expected_revision: i64,
        settings: &EgressSettings,
        membership: Option<LeafMembership<'_>>,
    ) -> Result<PolicyUpdate> {
        if self.authority.is_some() {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let mut tx = self.begin_writer().await?;
        let owner = crate::vault::browser_owner(&mut tx, browser)
            .await
            .map_err(|_| RuntimeStoreError::Unauthorized)?;
        let binding = binding_in(&mut tx, route).await?;
        if owner.to_string() != binding.get::<&str, _>("owner_id") {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let update =
            update_policy_in(&mut tx, route, expected_revision, settings, membership).await?;
        if matches!(update, PolicyUpdate::Applied(_)) {
            tx.commit().await.map_err(db)?;
        }
        Ok(update)
    }
}

/// The owner's edit in the caller's writer transaction. The caller has
/// checked that the binding belongs to the signed-in owner.
pub(super) async fn update_policy_in(
    tx: &mut SqliteConnection,
    route: &SendScope,
    expected_revision: i64,
    settings: &EgressSettings,
    membership: Option<LeafMembership<'_>>,
) -> Result<PolicyUpdate> {
    let binding = binding_in(tx, route).await?;
    let can_update: bool = sqlx::query_scalar(
        "SELECT owner_kind='core' FROM whatsapp_sender_accounts WHERE account_id=?",
    )
    .bind(&route.account_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if !can_update {
        return Err(RuntimeStoreError::Fenced);
    }
    let current = policy_in(tx, &binding).await?;
    if current.revision == 0
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_egress_policies WHERE binding_id=?)",
        )
        .bind(&route.binding_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?
    {
        return Err(RuntimeStoreError::Fenced);
    }
    if current.revision != expected_revision {
        return Err(RuntimeStoreError::Conflict);
    }
    let presentation = &settings.presentation;
    let old = &current.settings.presentation;
    if !presentation.valid()
        || presentation.switched_sequence != old.switched_sequence
        || presentation.switched_ms != old.switched_ms
    {
        return Err(RuntimeStoreError::InvalidInput);
    }
    // Unrelated changes may preserve an attestation. Removing the last
    // listed participant can only enable it after another metadata check.
    if settings.owner_only_verified
        && (!current.settings.owner_only_verified
            || (settings.owner_only() && !current.settings.owner_only())
            || membership.is_some())
    {
        let membership = membership.ok_or(RuntimeStoreError::Fenced)?;
        if membership.peer.account_id != route.account_id
            || membership.chat_id != route.chat_id
            || route.chat_kind != "group"
        {
            return Err(RuntimeStoreError::Fenced);
        }
        current_peer(tx, membership.peer, true).await?;
        if membership.members.is_empty()
            || membership
                .members
                .iter()
                .any(|id| !valid_id(id) || !membership.owner_accounts.contains(id))
        {
            return Ok(PolicyUpdate::MembershipDiscrepancy);
        }
    }
    let revision = next_revision(current.revision)?;
    let reviewed = owner_policy_digest(route, binding.get("generation"), settings)?;
    write_policy(tx, &binding, revision, settings, &reviewed).await?;
    Ok(PolicyUpdate::Applied(revision))
}

pub(super) async fn binding_in(tx: &mut SqliteConnection, route: &SendScope) -> Result<SqliteRow> {
    binding_with(tx, route, "enabled").await
}

/// The binding of a new cut or of its seal: as [`binding_in`], or paused because its chat is
/// archived. Nothing is sent for a paused one.
pub(super) async fn cut_binding_in(
    tx: &mut SqliteConnection,
    route: &SendScope,
) -> Result<SqliteRow> {
    let archived = crate::conversation::archive::archived_links_in(&mut *tx, &route.account_id)
        .await
        .map_err(db)?
        .contains(&route.binding_id);
    binding_with(tx, route, if archived { "paused" } else { "enabled" }).await
}

async fn binding_with(
    tx: &mut SqliteConnection,
    route: &SendScope,
    state: &str,
) -> Result<SqliteRow> {
    sqlx::query(
        "SELECT b.* FROM whatsapp_egress_bindings b
         JOIN whatsapp_ingress_bindings i USING(binding_id)
         WHERE b.binding_id=? AND b.account_id=? AND b.chat_id=? AND b.chat_kind=?
           AND b.enabled=1 AND i.state=? AND i.grant_generation=b.generation
           AND (b.owner_id,b.conversation_id,b.account_id,b.chat_id,b.chat_kind)
               =(i.owner_id,i.conversation_id,i.account_id,i.chat_id,i.chat_kind)",
    )
    .bind(&route.binding_id)
    .bind(&route.account_id)
    .bind(&route.chat_id)
    .bind(&route.chat_kind)
    .bind(state)
    .fetch_optional(tx)
    .await
    .map_err(db)?
    .ok_or(RuntimeStoreError::Fenced)
}

pub(super) async fn policy_in(
    tx: &mut SqliteConnection,
    binding: &SqliteRow,
) -> Result<EgressPolicy> {
    let row = sqlx::query(
        "SELECT * FROM whatsapp_egress_policies WHERE binding_id=? AND owner_id=?
         AND conversation_id=? AND binding_generation=?",
    )
    .bind(binding.get::<&str, _>("binding_id"))
    .bind(binding.get::<&str, _>("owner_id"))
    .bind(binding.get::<&str, _>("conversation_id"))
    .bind(binding.get::<i64, _>("generation"))
    .fetch_optional(tx)
    .await
    .map_err(db)?;
    row.as_ref()
        .map(policy)
        .transpose()
        .map(|policy| policy.unwrap_or_else(EgressPolicy::shared))
}

fn policy(row: &SqliteRow) -> Result<EgressPolicy> {
    let acknowledgement = row
        .get::<Option<String>, _>("acknowledgement_json")
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| RuntimeStoreError::Unavailable)?;
    Ok(EgressPolicy {
        revision: row.get("revision"),
        settings: EgressSettings {
            owner_only_verified: row.get("owner_only_verified"),
            has_listed_participants: row.get("has_listed_participants"),
            progress_updates: row.get("progress_updates"),
            deep_heartbeat: row.get("deep_heartbeat"),
            work_notices: row.get("work_notices"),
            presentation: EgressPresentation {
                deep_updates: row.get("deep_updates"),
                local_reply_mirror: row.get("local_reply_mirror"),
                connected_assistant_label: row.get("connected_assistant_label"),
                goal_footer_default: row.get("goal_footer_default"),
                reply_prefix: row.get("reply_prefix"),
                max_reply_chars: row.get("max_reply_chars"),
                append_debug_footer: row.get("append_debug_footer"),
                footer_suppressed: row.get("footer_suppressed"),
                acknowledgement,
                switched_sequence: row.get("switched_sequence"),
                switched_ms: row.get("switched_ms"),
            },
        },
    })
}

fn next_revision(revision: i64) -> Result<i64> {
    revision.checked_add(1).ok_or(RuntimeStoreError::Conflict)
}

async fn write_policy(
    tx: &mut SqliteConnection,
    binding: &SqliteRow,
    revision: i64,
    settings: &EgressSettings,
    reviewed: &str,
) -> Result<()> {
    let binding_id: &str = binding.get("binding_id");
    let presentation = &settings.presentation;
    sqlx::query(
        "INSERT INTO whatsapp_egress_policies
         (binding_id,owner_id,conversation_id,binding_generation,revision,owner_only_verified,
          has_listed_participants,progress_updates,deep_heartbeat,work_notices,reviewed_selector_digest,
          deep_updates,local_reply_mirror,connected_assistant_label,goal_footer_default,reply_prefix,
          max_reply_chars,append_debug_footer,footer_suppressed,acknowledgement_json,switched_sequence,
          switched_ms,updated_ms)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,max(?,unixepoch()*1000))
         ON CONFLICT(binding_id) DO UPDATE SET owner_id=excluded.owner_id,
          conversation_id=excluded.conversation_id,binding_generation=excluded.binding_generation,
          revision=excluded.revision,owner_only_verified=excluded.owner_only_verified,
          has_listed_participants=excluded.has_listed_participants,progress_updates=excluded.progress_updates,
          deep_heartbeat=excluded.deep_heartbeat,work_notices=excluded.work_notices,
          reviewed_selector_digest=excluded.reviewed_selector_digest,
          deep_updates=excluded.deep_updates,local_reply_mirror=excluded.local_reply_mirror,
          connected_assistant_label=excluded.connected_assistant_label,goal_footer_default=excluded.goal_footer_default,
          reply_prefix=excluded.reply_prefix,max_reply_chars=excluded.max_reply_chars,
          append_debug_footer=excluded.append_debug_footer,footer_suppressed=excluded.footer_suppressed,
          acknowledgement_json=excluded.acknowledgement_json,switched_sequence=excluded.switched_sequence,
          switched_ms=excluded.switched_ms,updated_ms=max(updated_ms,excluded.updated_ms)",
    )
    .bind(binding_id)
    .bind(binding.get::<&str, _>("owner_id"))
    .bind(binding.get::<&str, _>("conversation_id"))
    .bind(binding.get::<i64, _>("generation"))
    .bind(revision)
    .bind(settings.owner_only_verified)
    .bind(settings.has_listed_participants)
    .bind(settings.progress_updates)
    .bind(settings.deep_heartbeat)
    .bind(settings.work_notices)
    .bind(reviewed)
    .bind(presentation.deep_updates)
    .bind(presentation.local_reply_mirror)
    .bind(&presentation.connected_assistant_label)
    .bind(presentation.goal_footer_default)
    .bind(&presentation.reply_prefix)
    .bind(presentation.max_reply_chars)
    .bind(presentation.append_debug_footer)
    .bind(presentation.footer_suppressed)
    .bind(presentation.acknowledgement.as_ref().map(serde_json::Value::to_string))
    .bind(presentation.switched_sequence)
    .bind(presentation.switched_ms)
    .bind(presentation.switched_ms)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    // A prepared attempt may already have written and must be reconciled.
    sqlx::query(
        "UPDATE whatsapp_sends SET state='refused',retry_at_ms=NULL,
         updated_ms=max(updated_ms,unixepoch()*1000)
         WHERE binding_id=? AND state IN ('queued','retry_wait')",
    )
    .bind(binding_id)
    .execute(tx)
    .await
    .map_err(db)?;
    Ok(())
}
