use super::{
    policy::{binding_in, policy_in},
    *,
};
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
        let binding = binding_in(tx, &row.route).await?;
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
    Silent { kind: Silence, cause: String },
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
        let mut ids = Vec::new();
        if let ExportBody::Output(groups) | ExportBody::WorkNotice(groups) = body {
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
            ExportBody::Output(groups) | ExportBody::WorkNotice(groups) => {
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
