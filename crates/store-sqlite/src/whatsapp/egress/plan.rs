use super::{
    policy::{binding_in, cut_binding_in, policy_in},
    *,
};
use crate::production_runtime::retired_inputs::close_cut_input;
use orkestr_v2_contracts::MessageId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A reviewed Legacy binding and its independent output enumerators.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportCohort {
    pub route: SendScope,
    pub legacy_thread: String,
    /// Initial cursor for each producer. Includes the stopped Legacy journals
    /// and rediscovery sources in addition to the Core producers.
    pub producer_starts: BTreeMap<String, i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CutBinding {
    pub cohort: ExportCohort,
    pub generation: i64,
    pub owner: String,
    pub conversation: String,
    pub after_send_sequence: i64,
}

/// Record the reviewed cohort in the writer transaction that gives Core
/// custody. Core-only parked chats have no Legacy export cohort.
pub async fn open_whatsapp_export_cut_in(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
    manifest_digest: &str,
    cohort: &[ExportCohort],
) -> Result<()> {
    if !valid_id(account) || generation <= 0 || !valid_digest(manifest_digest) {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let previous = sqlx::query(
        "SELECT cut_generation,manifest_digest,cohort_json FROM whatsapp_export_cuts
         WHERE account_id=? ORDER BY cut_generation DESC LIMIT 1",
    )
    .bind(account)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let mut cohort: Vec<_> = cohort.iter().collect();
    cohort.sort_by_key(|row| row.route.binding_id.as_str());
    if let Some(previous) = previous {
        let version: i64 = previous.get("cut_generation");
        if version == generation {
            let frozen: Vec<CutBinding> = decode(previous.get("cohort_json"))?;
            if previous.get::<&str, _>("manifest_digest") == manifest_digest
                && frozen.iter().map(|row| &row.cohort).eq(cohort)
            {
                return Ok(());
            }
            return Err(RuntimeStoreError::Conflict);
        }
        if version > generation || !sealed(tx, account, version).await? {
            return Err(RuntimeStoreError::Fenced);
        }
    }
    let mut bindings = BTreeSet::new();
    let mut cut = Vec::new();
    for row in cohort {
        if row.route.account_id != account
            || !valid_id(&row.legacy_thread)
            || !bindings.insert(&row.route.binding_id)
            || !row.producer_starts.contains_key("legacy_outbox")
            || !row.producer_starts.contains_key("legacy_rediscovery")
            || row
                .producer_starts
                .iter()
                .any(|(key, seq)| !valid_id(key) || *seq < 0)
        {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let binding = cut_binding_in(tx, &row.route).await?;
        // Never start the cohort after an unaccounted send. Older plans are
        // ignorable only when their own generation was sealed.
        let unaccounted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_sends s
             LEFT JOIN whatsapp_export_parts m USING(send_id)
             LEFT JOIN whatsapp_export_plans p USING(plan_id)
             LEFT JOIN whatsapp_reversal_inventories r
                 ON (r.account_id,r.cut_generation)=(p.account_id,p.cut_generation)
             WHERE s.binding_id=? AND r.account_id IS NULL)",
        )
        .bind(&row.route.binding_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if unaccounted {
            return Err(RuntimeStoreError::Conflict);
        }
        cut.push(CutBinding {
            cohort: row.clone(),
            generation: binding.get("generation"),
            owner: binding.get("owner_id"),
            conversation: binding.get("conversation_id"),
            after_send_sequence: binding.get("last_send_sequence"),
        });
    }
    sqlx::query("INSERT INTO whatsapp_export_cuts VALUES(?,?,?,?)")
        .bind(account)
        .bind(generation)
        .bind(manifest_digest)
        .bind(canonical(&cut)?)
        .execute(tx)
        .await
        .map_err(db)?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ExportKey {
    pub binding_id: String,
    pub producer: String,
    pub export_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportSource {
    pub key: ExportKey,
    pub cut_generation: i64,
    pub parent_public_message_id: String,
    pub source_id: String,
    pub source_revision: i64,
    pub source_cursor: i64,
    /// Durable, replayable reference to the original Legacy payload.
    pub adoption_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Silence {
    NoReply,
    Superseded,
    Suppressed,
}

pub enum ExportBody {
    Output(Vec<ExportGroup>),
    WorkNotice(Vec<ExportGroup>),
    /// The notice of an input a release cut held; committed only together
    /// with the retirement of that input ([`close_cut_input`]).
    Closing(Vec<ExportGroup>, MessageId),
    Silent {
        kind: Silence,
        cause: String,
    },
}

pub struct ExportGroup {
    pub input: Uuid,
    pub effect_id: String,
    pub parts: Vec<ReplyPart>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Slot {
    pub group: String,
    pub input: Uuid,
    pub part_index: i64,
    pub action_digest: String,
    pub file: Option<FileCustody>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Plan {
    pub version: i64,
    pub binding: CutBinding,
    pub source: ExportSource,
    pub source_input: Uuid,
    pub work_notice: bool,
    pub policy_revision: i64,
    pub slots: Vec<Slot>,
    pub silence: Option<(Silence, String)>,
    /// Set by the reversal when a send of this plan was still queued: the
    /// output was not delivered and was not refused by policy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_at_reversal: bool,
}

impl Store {
    /// Render under the current policy and commit the complete export in one
    /// writer transaction. All group inputs must already be registered.
    pub async fn queue_whatsapp_export(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        route: &SendScope,
        source: &ExportSource,
        input: Uuid,
        render: impl FnOnce(&EgressSettings) -> Result<ExportBody>,
    ) -> Result<Vec<String>> {
        let mut tx = self.begin_writer().await?;
        let binding = binding_in(&mut tx, route).await?;
        let (owner, conversation, _) = self
            .whatsapp_reply_authority_in(&mut tx, credential, producer, input)
            .await?;
        if producer.account_scope() != route.account_id
            || source.key.binding_id != route.binding_id
            || owner != binding.get::<&str, _>("owner_id")
            || conversation != binding.get::<&str, _>("conversation_id")
        {
            return Err(RuntimeStoreError::Fenced);
        }
        let (_, bindings) = cut_in(&mut tx, &route.account_id, source.cut_generation).await?;
        let frozen = bindings
            .into_iter()
            .find(|row| &row.cohort.route == route)
            .ok_or(RuntimeStoreError::Fenced)?;
        let start = frozen
            .cohort
            .producer_starts
            .get(&source.key.producer)
            .ok_or(RuntimeStoreError::Fenced)?;
        if frozen.owner != owner
            || frozen.conversation != conversation
            || frozen.generation != binding.get::<i64, _>("generation")
            || source.source_cursor <= *start
        {
            return Err(RuntimeStoreError::Fenced);
        }
        let policy = policy_in(&mut tx, &binding).await?;
        let body = render(&policy.settings)?;
        let work_notice = matches!(body, ExportBody::WorkNotice(_));
        if work_notice && (route.chat_kind != "group" || !policy.settings.admits_work_notice()) {
            return Err(RuntimeStoreError::Fenced);
        }
        let mut plan = Plan {
            version: 1,
            binding: frozen,
            source: source.clone(),
            source_input: input,
            work_notice,
            policy_revision: policy.revision,
            slots: Vec::new(),
            silence: None,
            pending_at_reversal: false,
        };
        plan.describe(input, &body)?;
        let encoded = canonical(&plan)?;
        let id = canonical_digest(&(1, &route.account_id, &source.key))?;
        let prior: Option<String> =
            sqlx::query_scalar("SELECT plan_json FROM whatsapp_export_plans WHERE plan_id=?")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        if let Some(prior) = prior {
            if prior != encoded {
                return Err(RuntimeStoreError::Conflict);
            }
            let ids = part_ids(&mut tx, &id).await?;
            if ids.len() != plan.slots.len() {
                return Err(RuntimeStoreError::Conflict);
            }
            return Ok(ids);
        }
        let can_write: bool = sqlx::query_scalar(
            "SELECT owner_kind='core' FROM whatsapp_sender_accounts WHERE account_id=?",
        )
        .bind(&route.account_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if !can_write || sealed(&mut tx, &route.account_id, source.cut_generation).await? {
            return Err(RuntimeStoreError::Fenced);
        }
        sqlx::query("INSERT INTO whatsapp_export_plans VALUES(?,?,?,?,?,?,?,?,?)")
            .bind(&id)
            .bind(&route.account_id)
            .bind(&route.binding_id)
            .bind(source.cut_generation)
            .bind(&source.key.producer)
            .bind(&source.key.export_id)
            .bind(plan.binding.generation)
            .bind(plan.policy_revision)
            .bind(&encoded)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if let ExportBody::Closing(_, message) = &body {
            close(&mut tx, producer, message).await?;
        }
        let mut ids = Vec::new();
        if let ExportBody::Output(groups)
        | ExportBody::WorkNotice(groups)
        | ExportBody::Closing(groups, _) = body
        {
            for group in groups {
                let sends = self
                    .queue_whatsapp_reply_in(
                        &mut tx,
                        credential,
                        producer,
                        route,
                        (group.input, &group.effect_id),
                        &group.parts,
                    )
                    .await?;
                for send in sends {
                    sqlx::query("INSERT INTO whatsapp_export_parts VALUES(?,?,?,?,?)")
                        .bind(&id)
                        .bind(ids.len() as i64)
                        .bind(&send)
                        .bind(&route.account_id)
                        .bind(&route.chat_id)
                        .execute(&mut *tx)
                        .await
                        .map_err(db)?;
                    ids.push(send);
                }
            }
        }
        tx.commit().await.map_err(db)?;
        Ok(ids)
    }
}

/// Retire the input a notice closes. An input that may still run ends the
/// transaction: neither the retirement nor the notice is written.
pub(super) async fn close(
    tx: &mut SqliteConnection,
    producer: &AutomaticReplyProducer,
    message: &MessageId,
) -> Result<()> {
    let (owner, conversation) = producer.scope();
    if close_cut_input(tx, owner, conversation, message).await? {
        Ok(())
    } else {
        Err(RuntimeStoreError::Conflict)
    }
}

/// How an MCP-delegated reply is queued for a binding.
pub(super) enum DelegatedGate {
    /// No policy and no open cut: the plain queued send.
    Plain,
    /// Under the account's open cut: the send must be planned.
    Planned,
    /// Managed but not a member of the open cut: queue nothing.
    Refused,
}

pub(super) async fn delegated_gate_in(
    tx: &mut SqliteConnection,
    binding: &SqliteRow,
) -> Result<DelegatedGate> {
    let account: &str = binding.get("account_id");
    let managed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_egress_policies WHERE binding_id=?)",
    )
    .bind(binding.get::<&str, _>("binding_id"))
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let cut = latest_open_cut(tx, account).await?;
    Ok(match (cut, managed) {
        (None, false) => DelegatedGate::Plain,
        (Some(generation), _) => {
            let member =
                super::open_cut_member_in(tx, account, generation, binding.get("binding_id"))
                    .await?;
            if member.is_some() {
                DelegatedGate::Planned
            } else {
                DelegatedGate::Refused
            }
        }
        (None, true) => DelegatedGate::Refused,
    })
}

async fn latest_open_cut(tx: &mut SqliteConnection, account: &str) -> Result<Option<i64>> {
    Ok(super::open_cut_in(tx, account)
        .await?
        .map(|cut| cut.generation))
}

/// The plan of one delegated reply: a `core` export of a single message, so
/// the reversal inventory holds it like every other send.
pub(super) async fn plan_delegated_send_in(
    tx: &mut SqliteConnection,
    binding_row: &SqliteRow,
    input: Uuid,
    send_id: &str,
    export_id: &str,
    action_json: &str,
) -> Result<()> {
    let route = SendScope {
        binding_id: binding_row.get::<&str, _>("binding_id").to_owned(),
        account_id: binding_row.get::<&str, _>("account_id").to_owned(),
        chat_id: binding_row.get::<&str, _>("chat_id").to_owned(),
        chat_kind: binding_row.get::<&str, _>("chat_kind").to_owned(),
    };
    let generation = latest_open_cut(tx, &route.account_id)
        .await?
        .ok_or(RuntimeStoreError::Fenced)?;
    let (_, bindings) = cut_in(tx, &route.account_id, generation).await?;
    let frozen = bindings
        .into_iter()
        .find(|row| row.cohort.route == route)
        .ok_or(RuntimeStoreError::Fenced)?;
    let current = binding_in(tx, &route).await?;
    let start = *frozen
        .cohort
        .producer_starts
        .get(super::CORE_PRODUCER)
        .ok_or(RuntimeStoreError::Fenced)?;
    if frozen.generation != current.get::<i64, _>("generation")
        || frozen.owner != current.get::<&str, _>("owner_id")
        || frozen.conversation != current.get::<&str, _>("conversation_id")
    {
        return Err(RuntimeStoreError::Fenced);
    }
    let policy = policy_in(tx, &current).await?;
    let source = ExportSource {
        key: ExportKey {
            binding_id: route.binding_id.clone(),
            producer: super::CORE_PRODUCER.to_owned(),
            export_id: export_id.to_owned(),
        },
        cut_generation: generation,
        parent_public_message_id: export_id.to_owned(),
        source_id: export_id.to_owned(),
        source_revision: 1,
        source_cursor: start + 1,
        adoption_ref: None,
    };
    if !valid_id(export_id) {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let plan = Plan {
        version: 1,
        binding: frozen,
        source,
        source_input: input,
        work_notice: false,
        policy_revision: policy.revision,
        slots: vec![Slot {
            group: export_id.to_owned(),
            input,
            part_index: 0,
            action_digest: crate::digest(action_json),
            file: None,
        }],
        silence: None,
        pending_at_reversal: false,
    };
    let id = canonical_digest(&(1, &route.account_id, &plan.source.key))?;
    sqlx::query("INSERT INTO whatsapp_export_plans VALUES(?,?,?,?,?,?,?,?,?)")
        .bind(&id)
        .bind(&route.account_id)
        .bind(&route.binding_id)
        .bind(generation)
        .bind(&plan.source.key.producer)
        .bind(&plan.source.key.export_id)
        .bind(plan.binding.generation)
        .bind(plan.policy_revision)
        .bind(canonical(&plan)?)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("INSERT INTO whatsapp_export_parts VALUES(?,?,?,?,?)")
        .bind(&id)
        .bind(0_i64)
        .bind(send_id)
        .bind(&route.account_id)
        .bind(&route.chat_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    Ok(())
}

impl Plan {
    fn describe(&mut self, input: Uuid, body: &ExportBody) -> Result<()> {
        let source = &self.source;
        if !valid_id(&source.key.export_id)
            || !valid_id(&source.parent_public_message_id)
            || !valid_id(&source.source_id)
            || source.source_revision < 0
            || source
                .adoption_ref
                .as_deref()
                .is_some_and(|id| !valid_id(id))
        {
            return Err(RuntimeStoreError::InvalidInput);
        }
        match body {
            ExportBody::Output(groups)
            | ExportBody::WorkNotice(groups)
            | ExportBody::Closing(groups, _) => {
                if groups.first().is_none_or(|group| group.input != input) {
                    return Err(RuntimeStoreError::InvalidInput);
                }
                for (index, group) in groups.iter().enumerate() {
                    if group.parts.is_empty() || group.parts.len() > MAX_FILES + 1 {
                        return Err(RuntimeStoreError::InvalidInput);
                    }
                    let export = &source.key.export_id;
                    let effect = if index == 0 {
                        export.clone()
                    } else {
                        format!("{export}#{index}")
                    };
                    if group.effect_id != effect {
                        return Err(RuntimeStoreError::InvalidInput);
                    }
                    for (part_index, part) in group.parts.iter().enumerate() {
                        self.slots.push(Slot {
                            group: group.effect_id.clone(),
                            input: group.input,
                            part_index: part_index as i64,
                            action_digest: crate::digest(&part.action_json),
                            file: part.file.clone(),
                        });
                    }
                }
            }
            ExportBody::Silent { kind, cause } if valid_id(cause) => {
                self.silence = Some((kind.clone(), cause.clone()));
            }
            ExportBody::Silent { .. } => return Err(RuntimeStoreError::InvalidInput),
        }
        Ok(())
    }
}

pub(super) async fn cut_in(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
) -> Result<(String, Vec<CutBinding>)> {
    let (manifest, cohort): (String, String) = sqlx::query_as(
        "SELECT manifest_digest,cohort_json FROM whatsapp_export_cuts
         WHERE account_id=? AND cut_generation=?",
    )
    .bind(account)
    .bind(generation)
    .fetch_optional(tx)
    .await
    .map_err(db)?
    .ok_or(RuntimeStoreError::Fenced)?;
    Ok((manifest, decode(&cohort)?))
}

pub(super) async fn sealed(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_reversal_inventories
                        WHERE account_id=? AND cut_generation=?)",
    )
    .bind(account)
    .bind(generation)
    .fetch_one(tx)
    .await
    .map_err(db)
}

async fn part_ids(tx: &mut SqliteConnection, id: &str) -> Result<Vec<String>> {
    sqlx::query_scalar("SELECT send_id FROM whatsapp_export_parts WHERE plan_id=? ORDER BY ordinal")
        .bind(id)
        .fetch_all(tx)
        .await
        .map_err(db)
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str(json).map_err(|_| RuntimeStoreError::Conflict)
}
