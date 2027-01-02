//! Enrollment of one new binding into an account that Core routes.
//!
//! A chat created while Core owns the account is enrolled on its own, with
//! the rows and checks of a manifest enrollment: the ingress binding, its
//! aliases with exactly one owner participant, and the matching egress binding,
//! all in one transaction. The switch preconditions therefore keep holding for
//! every enabled binding of the account.
use super::owner::runtime;
use super::policies::{enroll_default_policy_in, EnrollFailure};
use super::ManifestEgressPolicy;
use super::{
    enroll_aliases, enroll_binding, enroll_egress, wire_id, ManifestAlias, ManifestBinding,
    ManifestChatKind, ManifestRole, RouteManifest, MANIFEST_FORMAT,
};
use crate::conversation::archive::archived_in;
use crate::whatsapp::egress::{append_core_chat_in, open_cut_in, SendScope};
use crate::{db, OwnerId, Store};
use std::{collections::BTreeMap, sync::Mutex};

static DEFAULT_POLICIES: Mutex<BTreeMap<String, ManifestEgressPolicy>> =
    Mutex::new(BTreeMap::new());

fn policy_key(owner: &str, account: &str) -> String {
    format!("{owner}/{account}")
}

/// Remember the manifest's default egress policy for the owner's chats on
/// the account created later (`None` forgets it). The route selector
/// registers it at every Core start, so it is never stale across a restart.
/// It is keyed by owner and account, so unrelated stores never share one.
pub fn register_default_egress_policy(
    owner: &str,
    account: &str,
    policy: Option<ManifestEgressPolicy>,
) {
    let mut policies = DEFAULT_POLICIES.lock().unwrap();
    let key = policy_key(owner, account);
    match policy {
        Some(policy) => policies.insert(key, policy),
        None => policies.remove(&key),
    };
}

/// Whether a chat created now can be enrolled: with an open cut the
/// manifest must have supplied a default egress policy. Checked before the
/// WhatsApp group exists, so a refusal never orphans one.
pub async fn whatsapp_chat_enrollable(
    store: &Store,
    owner: &OwnerId,
    account: &str,
) -> Result<bool> {
    let mut tx = store.pool.begin().await.map_err(db)?;
    let open = open_cut_in(&mut tx, account).await.map_err(runtime)?;
    Ok(open.is_none() || default_policy(&owner.to_string(), account).is_some())
}

/// The policy of a chat created now. The manifest's template comes from the
/// move to Core, when every chat had its footer held back. A chat that holds
/// only the owner starts with it, like the owner's other chats; with other
/// members it stays held back, because it shows the owner's provider quota.
/// `append_debug_footer=false` still turns it off for the whole account.
fn default_policy(owner: &str, account: &str) -> Option<ManifestEgressPolicy> {
    let mut policy = DEFAULT_POLICIES
        .lock()
        .unwrap()
        .get(&policy_key(owner, account))
        .cloned()?;
    if policy.owner_only_verified && !policy.has_listed_participants {
        policy.footer_suppressed = false;
    }
    Some(policy)
}
use orkestr_v2_application::{Result, StoreError};
use serde::Serialize;

/// One enrolled binding read back as its manifest entry.
#[derive(Debug, Clone, Serialize)]
pub struct EnrolledBinding {
    pub account_id: String,
    pub owner_id: String,
    pub state: String,
    /// Active aliases, ordered by sender.
    pub binding: ManifestBinding,
    /// An enabled egress binding matches the ingress binding exactly.
    pub egress_matches: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct BindingEnrollment {
    /// `false` when the same rows were already enrolled.
    pub created: bool,
    pub aliases_created: usize,
}

impl Store {
    /// Enroll one binding of `account_id` for `owner`. A replay of the same
    /// rows changes nothing and a difference refuses (`Conflict`), exactly as
    /// for a manifest. The account must exist and Core must own it: a binding
    /// is never added to an account that the adapter route serves, where it
    /// would have no transport. Every binding of the account belongs to the
    /// same owner. The conversation must be the owner's (`NotFound`).
    pub async fn enroll_whatsapp_binding(
        &self,
        account_id: &str,
        owner: &OwnerId,
        binding: &ManifestBinding,
    ) -> Result<BindingEnrollment> {
        let owner = owner.to_string();
        // The manifest checks of this one binding, unchanged.
        RouteManifest {
            format: MANIFEST_FORMAT.into(),
            peer_rotation_from: None,
            account_id: account_id.into(),
            peer_id: "0".repeat(64),
            owner_id: owner.clone(),
            default_egress_policy: None,
            bindings: vec![binding.clone()],
        }
        .validate()?;
        if !wire_id(account_id) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let route: Option<String> = sqlx::query_scalar(
            "SELECT s.owner_kind FROM whatsapp_sender_accounts s
             JOIN whatsapp_transport_accounts t USING(account_id) WHERE s.account_id=?",
        )
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        match route.as_deref() {
            None => return Err(StoreError::NotFound),
            Some("core") => {}
            Some(_) => return Err(StoreError::Conflict),
        }
        let foreign: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings WHERE account_id=? AND owner_id<>?)",
        )
        .bind(account_id)
        .bind(&owner)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if foreign {
            return Err(StoreError::Conflict);
        }
        // Also for a link it already has: a replay must not route it again.
        if archived_in(&mut tx, &owner, &binding.conversation_id)
            .await
            .map_err(db)?
        {
            return Err(StoreError::Archived);
        }
        let created = enroll_binding(&mut tx, account_id, &owner, binding).await?;
        let aliases_created = enroll_aliases(&mut tx, binding).await?;
        enroll_egress(&mut tx, account_id, &owner, binding).await?;
        // While a cut is open the chat joins it under the manifest's default
        // egress policy; with no template it is refused, never left unmanaged.
        let open = open_cut_in(&mut tx, account_id).await.map_err(runtime)?;
        if open
            .as_ref()
            .is_some_and(|cut| !cut.starts.contains_key(&binding.binding_id))
        {
            let template = binding
                .egress_policy
                .clone()
                .or_else(|| default_policy(&owner, account_id));
            let Some(template) = template else {
                return Err(StoreError::Conflict);
            };
            let route = SendScope {
                binding_id: binding.binding_id.clone(),
                account_id: account_id.into(),
                chat_id: binding.chat_id.clone(),
                chat_kind: binding.chat_kind.as_str().into(),
            };
            enroll_default_policy_in(&mut tx, &route, &binding.conversation_id, &template)
                .await
                .map_err(|failure| match failure {
                    EnrollFailure::Refused(reason) => {
                        eprintln!("ALERT whatsapp_binding_policy_refused reason={reason}");
                        StoreError::Conflict
                    }
                    EnrollFailure::Store(error) => error,
                })?;
            append_core_chat_in(&mut tx, account_id, &route)
                .await
                .map_err(runtime)?;
        }
        tx.commit().await.map_err(db)?;
        Ok(BindingEnrollment {
            created,
            aliases_created,
        })
    }
}

impl Store {
    /// The enrolled rows of one binding, for receipts and checks.
    pub async fn enrolled_whatsapp_binding(
        &self,
        binding_id: &str,
    ) -> Result<Option<EnrolledBinding>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some(row) = sqlx::query(
            "SELECT i.account_id,i.chat_id,i.chat_kind,i.owner_id,i.conversation_id,i.state,
                    i.pending_limit,i.attachments_enabled,
                    EXISTS(SELECT 1 FROM whatsapp_egress_bindings e WHERE e.binding_id=i.binding_id
                      AND e.enabled=1 AND e.generation=i.grant_generation AND e.account_id=i.account_id
                      AND e.chat_id=i.chat_id AND e.chat_kind=i.chat_kind AND e.owner_id=i.owner_id
                      AND e.conversation_id=i.conversation_id) AS egress_matches
             FROM whatsapp_ingress_bindings i WHERE i.binding_id=?",
        )
        .bind(binding_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        else {
            return Ok(None);
        };
        let aliases: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT sender_id,participant_id,role,label FROM whatsapp_ingress_aliases
             WHERE binding_id=? AND active=1 ORDER BY sender_id",
        )
        .bind(binding_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        use sqlx::Row;
        let chat_kind = match row.get::<&str, _>("chat_kind") {
            "group" => ManifestChatKind::Group,
            _ => ManifestChatKind::Direct,
        };
        Ok(Some(EnrolledBinding {
            account_id: row.get("account_id"),
            owner_id: row.get("owner_id"),
            state: row.get("state"),
            egress_matches: row.get("egress_matches"),
            binding: ManifestBinding {
                binding_id: binding_id.to_owned(),
                chat_id: row.get("chat_id"),
                chat_kind,
                conversation_id: row.get("conversation_id"),
                pending_limit: u16::try_from(row.get::<i64, _>("pending_limit"))
                    .map_err(|_| StoreError::Unavailable)?,
                attachments_enabled: row.get("attachments_enabled"),
                instructions_path: None,
                label_owner: false,
                egress_policy: None,
                aliases: aliases
                    .into_iter()
                    .map(|(sender_id, participant_id, role, label)| ManifestAlias {
                        sender_id,
                        participant_id,
                        role: if role == "owner" {
                            ManifestRole::Owner
                        } else {
                            ManifestRole::Member
                        },
                        label,
                    })
                    .collect(),
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::SwitchOutcome;
    use super::*;
    use sha2::{Digest, Sha256};
    use uuid::Uuid;

    const ACCOUNT: &str = "fixture-sender";

    fn owner_alias(sender: &str) -> ManifestAlias {
        ManifestAlias {
            sender_id: sender.into(),
            participant_id: "owner".into(),
            role: ManifestRole::Owner,
            label: "Owner".into(),
        }
    }

    fn binding(id: &str, chat: &str, conversation: &str) -> ManifestBinding {
        ManifestBinding {
            binding_id: id.into(),
            chat_id: chat.into(),
            chat_kind: ManifestChatKind::Group,
            conversation_id: conversation.into(),
            pending_limit: 24,
            attachments_enabled: true,
            instructions_path: None,
            label_owner: false,
            egress_policy: None,
            aliases: vec![owner_alias("10000000001@c.us")],
        }
    }

    async fn conversation(store: &Store, owner: &OwnerId) -> String {
        let id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
            .bind(&id)
            .bind(owner.to_string())
            .execute(&store.pool)
            .await
            .unwrap();
        id
    }

    async fn count(store: &Store, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&store.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn one_binding_enrolls_only_while_core_owns_the_account() {
        let scratch = crate::test_template::Scratch::new();
        let store = Store::open(&scratch.db()).await.unwrap();
        let home = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
        let fresh = conversation(&store, &owner).await;
        let new = binding("fixture-binding-new", "fixture-group-new@g.us", &fresh);

        // No route yet: nothing to enroll into.
        assert!(matches!(
            store.enroll_whatsapp_binding(ACCOUNT, &owner, &new).await,
            Err(StoreError::NotFound)
        ));
        let manifest = RouteManifest {
            format: MANIFEST_FORMAT.into(),
            peer_rotation_from: None,
            account_id: ACCOUNT.into(),
            peer_id: format!("{:x}", Sha256::digest(b"synthetic leaf certificate")),
            owner_id: owner.to_string(),
            default_egress_policy: None,
            bindings: vec![binding(
                "fixture-binding-000",
                "fixture-group-000@g.us",
                &home.to_string(),
            )],
        };
        store.enroll_whatsapp_route(&manifest).await.unwrap();
        // The adapter route serves the account: refused, nothing written.
        assert!(matches!(
            store.enroll_whatsapp_binding(ACCOUNT, &owner, &new).await,
            Err(StoreError::Conflict)
        ));
        assert_eq!(
            count(&store, "SELECT count(*) FROM whatsapp_ingress_bindings").await,
            1
        );
        assert!(matches!(
            store.take_whatsapp_route(ACCOUNT).await.unwrap(),
            SwitchOutcome::Switched { .. }
        ));

        // A chat archived before its link was created never gets one.
        let gone = conversation(&store, &owner).await;
        store.save_session("synthetic", &owner).await.unwrap();
        store
            .archive_conversation(
                "synthetic",
                &owner,
                &orkestr_v2_contracts::ConversationId(gone.parse().unwrap()),
            )
            .await
            .unwrap();
        let late = binding("fixture-binding-gone", "fixture-group-gone@g.us", &gone);
        assert!(matches!(
            store.enroll_whatsapp_binding(ACCOUNT, &owner, &late).await,
            Err(StoreError::Archived)
        ));

        let enrolled = store
            .enroll_whatsapp_binding(ACCOUNT, &owner, &new)
            .await
            .unwrap();
        assert_eq!(
            enrolled,
            BindingEnrollment {
                created: true,
                aliases_created: 1
            }
        );
        let read = store
            .enrolled_whatsapp_binding("fixture-binding-new")
            .await
            .unwrap()
            .unwrap();
        assert!(read.egress_matches && read.state == "enabled");
        assert_eq!(
            serde_json::to_value(&read.binding).unwrap(),
            serde_json::to_value(&new).unwrap()
        );
        assert!(store
            .enrolled_whatsapp_binding("fixture-binding-none")
            .await
            .unwrap()
            .is_none());
        // A replay changes nothing; a differing replay refuses.
        assert_eq!(
            store
                .enroll_whatsapp_binding(ACCOUNT, &owner, &new)
                .await
                .unwrap(),
            BindingEnrollment {
                created: false,
                aliases_created: 0
            }
        );
        let mut changed = new.clone();
        changed.pending_limit = 8;
        assert!(matches!(
            store
                .enroll_whatsapp_binding(ACCOUNT, &owner, &changed)
                .await,
            Err(StoreError::Conflict)
        ));
        let mut second_owner = new.clone();
        second_owner.aliases.push(ManifestAlias {
            participant_id: "other".into(),
            ..owner_alias("10000000002@c.us")
        });
        assert!(matches!(
            store
                .enroll_whatsapp_binding(ACCOUNT, &owner, &second_owner)
                .await,
            Err(StoreError::Invalid)
        ));
        // The same chat under another binding, or another conversation's
        // binding id, is refused as a whole.
        let other = conversation(&store, &owner).await;
        for duplicate in [
            binding("fixture-binding-dup", "fixture-group-new@g.us", &other),
            binding("fixture-binding-new", "fixture-group-dup@g.us", &other),
        ] {
            assert!(matches!(
                store
                    .enroll_whatsapp_binding(ACCOUNT, &owner, &duplicate)
                    .await,
                Err(StoreError::Conflict)
            ));
        }
        // Another owner's conversation is not found.
        let stranger = OwnerId(Uuid::new_v4());
        assert!(store
            .enroll_whatsapp_binding(ACCOUNT, &stranger, &new)
            .await
            .is_err());

        // The account stays complete: every enabled binding routes.
        let report = store.whatsapp_route_report(ACCOUNT).await.unwrap();
        assert_eq!((report.bindings_enabled, report.bindings_total), (2, 2));
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM whatsapp_egress_bindings e JOIN whatsapp_ingress_bindings i
                 USING(binding_id) WHERE e.enabled=1 AND e.generation=i.grant_generation
                 AND e.chat_id=i.chat_id AND e.conversation_id=i.conversation_id"
            )
            .await,
            2
        );
        assert_eq!(
            store.take_whatsapp_route(ACCOUNT).await.unwrap(),
            SwitchOutcome::Unchanged
        );
        // The manifest replay at the next start leaves the new binding alone.
        let replay = store.enroll_whatsapp_route(&manifest).await.unwrap();
        assert_eq!((replay.created, replay.unchanged), (0, 1));
        assert_eq!(
            count(&store, "SELECT count(*) FROM whatsapp_ingress_bindings").await,
            2
        );
        // Archived after its link was created: a replay gives it no route.
        store
            .archive_conversation(
                "synthetic",
                &owner,
                &orkestr_v2_contracts::ConversationId(fresh.parse().unwrap()),
            )
            .await
            .unwrap();
        assert!(matches!(
            store.enroll_whatsapp_binding(ACCOUNT, &owner, &new).await,
            Err(StoreError::Archived)
        ));
        store.close().await;
    }

    fn template() -> ManifestEgressPolicy {
        ManifestEgressPolicy {
            selector_sha256: "c".repeat(64),
            owner_only_verified: true,
            has_listed_participants: false,
            progress_updates: true,
            deep_heartbeat: true,
            work_notices: false,
            deep_updates: None,
            local_reply_mirror: true,
            connected_assistant_label: None,
            goal_footer_default: false,
            reply_prefix: Some("fixture:".into()),
            max_reply_chars: None,
            append_debug_footer: false,
            footer_suppressed: false,
            acknowledgement: None,
        }
    }

    /// ORK-1169: the manifest's template held the footer back for new chats.
    #[test]
    fn a_new_chat_of_only_the_owner_starts_with_the_footer() {
        let owner = Uuid::new_v4().to_string();
        let held = ManifestEgressPolicy {
            append_debug_footer: true,
            footer_suppressed: true,
            ..template()
        };
        let with_member = ManifestEgressPolicy {
            has_listed_participants: true,
            ..held.clone()
        };
        let not_verified = ManifestEgressPolicy {
            owner_only_verified: false,
            ..held.clone()
        };
        for (given, suppressed) in [(&held, false), (&with_member, true), (&not_verified, true)] {
            register_default_egress_policy(&owner, ACCOUNT, Some(given.clone()));
            let policy = default_policy(&owner, ACCOUNT).unwrap();
            assert_eq!(
                policy,
                ManifestEgressPolicy {
                    footer_suppressed: suppressed,
                    ..given.clone()
                },
                "nothing else changes"
            );
        }
        register_default_egress_policy(&owner, ACCOUNT, None);
        assert!(default_policy(&owner, ACCOUNT).is_none());
    }

    #[tokio::test]
    async fn a_chat_created_after_the_cut_joins_it_under_the_default_policy_or_not_at_all() {
        let scratch = crate::test_template::Scratch::new();
        let store = Store::open(&scratch.db()).await.unwrap();
        let home = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
        let mut first = binding(
            "fixture-binding-000",
            "fixture-group-000@g.us",
            &home.to_string(),
        );
        first.egress_policy = Some(template());
        let manifest = RouteManifest {
            format: MANIFEST_FORMAT.into(),
            peer_rotation_from: None,
            account_id: ACCOUNT.into(),
            peer_id: format!("{:x}", Sha256::digest(b"synthetic leaf certificate")),
            owner_id: owner.to_string(),
            default_egress_policy: None,
            bindings: vec![first],
        };
        store.enroll_whatsapp_route(&manifest).await.unwrap();
        let handover = super::super::fixture_handover(&manifest, 7);
        store
            .switch_whatsapp_route_with_cut(&manifest, &handover)
            .await
            .unwrap();
        let fresh = conversation(&store, &owner).await;
        let new = binding("fixture-binding-new", "fixture-group-new@g.us", &fresh);

        // No template: the chat is refused and nothing is enrolled.
        register_default_egress_policy(&owner.to_string(), ACCOUNT, None);
        assert!(matches!(
            store.enroll_whatsapp_binding(ACCOUNT, &owner, &new).await,
            Err(StoreError::Conflict)
        ));
        assert_eq!(
            count(&store, "SELECT count(*) FROM whatsapp_ingress_bindings").await,
            1
        );

        // With the manifest's template it joins the same cut with its policy.
        let held = ManifestEgressPolicy {
            footer_suppressed: true,
            ..template()
        };
        register_default_egress_policy(&owner.to_string(), ACCOUNT, Some(held));
        store
            .enroll_whatsapp_binding(ACCOUNT, &owner, &new)
            .await
            .unwrap();
        register_default_egress_policy(&owner.to_string(), ACCOUNT, None);
        let cut = store
            .whatsapp_open_export_cut(ACCOUNT)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cut.generation, 7);
        assert!(cut.starts.contains_key("fixture-binding-new"));
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM whatsapp_egress_policies WHERE binding_id='fixture-binding-new' AND revision=1
                 AND footer_suppressed=0"
            )
            .await,
            1
        );
        let id = orkestr_v2_contracts::ConversationId(fresh.parse().unwrap());
        // This template has `append_debug_footer: false`: off for the account.
        assert_eq!(
            store.whatsapp_status_footer(&owner, &id).await.unwrap(),
            Some(false)
        );
        sqlx::query("UPDATE whatsapp_egress_policies SET append_debug_footer=1 WHERE binding_id='fixture-binding-new'")
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            store.whatsapp_status_footer(&owner, &id).await.unwrap(),
            Some(true)
        );
        // A repeat is idempotent, and a restart accepts the cut with the
        // chat its handover does not name.
        store
            .enroll_whatsapp_binding(ACCOUNT, &owner, &new)
            .await
            .unwrap();
        let (outcome, _) = store
            .switch_whatsapp_route_with_cut(&manifest, &handover)
            .await
            .unwrap();
        assert_eq!(outcome, SwitchOutcome::Unchanged);
    }

    #[tokio::test]
    async fn a_restart_of_a_core_owned_account_without_a_cut_opens_the_handover_cut() {
        let scratch = crate::test_template::Scratch::new();
        let store = Store::open(&scratch.db()).await.unwrap();
        let home = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
        let mut first = binding(
            "fixture-binding-000",
            "fixture-group-000@g.us",
            &home.to_string(),
        );
        first.egress_policy = Some(template());
        let manifest = RouteManifest {
            format: MANIFEST_FORMAT.into(),
            peer_rotation_from: None,
            account_id: ACCOUNT.into(),
            peer_id: format!("{:x}", Sha256::digest(b"synthetic leaf certificate")),
            owner_id: owner.to_string(),
            default_egress_policy: None,
            bindings: vec![first],
        };
        store.enroll_whatsapp_route(&manifest).await.unwrap();
        // Core already owns the account and no cut was ever opened.
        store.take_whatsapp_route(ACCOUNT).await.unwrap();
        assert!(store
            .whatsapp_open_export_cut(ACCOUNT)
            .await
            .unwrap()
            .is_none());
        let handover = super::super::fixture_handover(&manifest, 9);
        let (outcome, _) = store
            .switch_whatsapp_route_with_cut(&manifest, &handover)
            .await
            .unwrap();
        assert_eq!(outcome, SwitchOutcome::Unchanged);
        let cut = store
            .whatsapp_open_export_cut(ACCOUNT)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cut.generation, 9);
        // A different handover afterwards is refused.
        let other = super::super::fixture_handover(&manifest, 10);
        let (outcome, _) = store
            .switch_whatsapp_route_with_cut(&manifest, &other)
            .await
            .unwrap();
        assert!(matches!(outcome, SwitchOutcome::Refused { .. }));
    }
}
