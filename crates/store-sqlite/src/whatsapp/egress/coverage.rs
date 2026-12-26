//! The cut cohort Core opens at the switch, and the producer windows it
//! seals at the reversal.
//!
//! Every cohort binding has three producers:
//!
//! - `legacy_outbox`: the stopped adapter outbox's export sequence. Its start
//!   is the handover's. The adapter units stay stopped while Core owns the
//!   account and Core cannot list their exports, so the handback must repeat
//!   the start; a moved outbox refuses the seal.
//! - `legacy_rediscovery`: Core sources the restarted adapter would export
//!   again, because it finds them through its own message cursor (timer and
//!   ledger finals, web mirrors and answers, thread-ask answers, task
//!   updates, questions of a rediscovered run). Each plan must name a
//!   message of the binding's conversation after the cut, and its cursor
//!   must be that message's sequence. The receipt then suppresses the
//!   adapter's copy when it materializes the export again. A rediscoverable
//!   source without a plan stays with the adapter: every cohort send is
//!   mapped to a plan, so Core sent nothing for it and the adapter exports
//!   it once.
//! - `core`: output only Core produces. Every cohort send must belong to a
//!   plan, so the window holds exactly the recorded plans.
//!
//! The two Core producers start at the conversation's latest message
//! sequence at the switch (the egress policy's switch point).
//!
//! - A `legacy_rediscovery` plan names the Core message its source belongs
//!   to (`source_id`) and carries that message's sequence as its cursor, the
//!   same cursor the adapter keeps. The window ends at the conversation's
//!   latest message sequence at the seal.
//! - A `core` plan carries the cursor `start + 1` and the window is
//!   `(start, start + 1]`: completeness comes from the mapped sends, not
//!   from a cursor.
use super::{
    inventory::{seal_with_reason_in, ProducerCoverage, ProducerFence, SealRefusal},
    plan::{cut_in, decode, sealed, CutBinding, Plan},
    *,
};
use crate::whatsapp::switch::{linked_handback_in, Handback, Handover};
use std::collections::{BTreeMap, BTreeSet};

pub const LEGACY_OUTBOX: &str = "legacy_outbox";
pub const LEGACY_REDISCOVERY: &str = "legacy_rediscovery";
pub const CORE_PRODUCER: &str = "core";
/// A chat created while Core owns the account joins the open cut under this
/// Legacy thread prefix: it has no Legacy history, so no outbox to hand back.
pub const CORE_CHAT_PREFIX: &str = "core-created-";

fn core_chat(row: &CutBinding) -> bool {
    row.cohort.legacy_thread.starts_with(CORE_CHAT_PREFIX)
}

/// Join a chat created after the cut to the account's open cut: same owner
/// and generation, producers starting at the conversation's present. Fails
/// closed (`Fenced`) when the account has no open cut.
pub(crate) async fn append_core_chat_in(
    tx: &mut SqliteConnection,
    account: &str,
    route: &SendScope,
) -> Result<i64> {
    let Some(generation) = latest_cut(tx, account).await? else {
        return Err(RuntimeStoreError::Fenced);
    };
    if sealed(tx, account, generation).await? {
        return Err(RuntimeStoreError::Fenced);
    }
    let (digest, mut cohort) = cut_in(tx, account, generation).await?;
    if cohort.iter().any(|row| &row.cohort.route == route) {
        return Ok(generation);
    }
    let binding = super::policy::binding_in(tx, route).await?;
    let conversation: String = binding.get("conversation_id");
    let start = conversation_sequence(tx, &conversation).await?;
    cohort.push(CutBinding {
        cohort: ExportCohort {
            route: route.clone(),
            legacy_thread: format!("{CORE_CHAT_PREFIX}{}", route.binding_id),
            producer_starts: BTreeMap::from([
                (LEGACY_OUTBOX.to_owned(), 0),
                (LEGACY_REDISCOVERY.to_owned(), start),
                (CORE_PRODUCER.to_owned(), start),
            ]),
        },
        generation: binding.get("generation"),
        owner: binding.get("owner_id"),
        conversation,
        after_send_sequence: binding.get("last_send_sequence"),
    });
    cohort.sort_by(|a, b| a.cohort.route.binding_id.cmp(&b.cohort.route.binding_id));
    sqlx::query(
        "UPDATE whatsapp_export_cuts SET cohort_json=? WHERE account_id=? AND cut_generation=?",
    )
    .bind(canonical(&cohort)?)
    .bind(account)
    .bind(generation)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let _ = digest;
    Ok(generation)
}

/// The seal attempt's result for one account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SealStatus {
    /// The account has no export cut.
    NoCut,
    Sealed {
        generation: i64,
        digest: String,
    },
    Refused {
        generation: i64,
        reason: SealRefusal,
    },
}

impl SealStatus {
    /// `none`, `sealed:<digest12>` or `refused:<reason>`.
    pub fn label(&self) -> String {
        match self {
            Self::NoCut => "none".into(),
            Self::Sealed { digest, .. } => format!("sealed:{}", &digest[..12]),
            Self::Refused { reason, .. } => format!("refused:{reason}"),
        }
    }
}

/// The open cut of an account, as producers see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenCut {
    pub generation: i64,
    /// Each cohort binding's producer starts.
    pub starts: BTreeMap<String, BTreeMap<String, i64>>,
}

async fn conversation_sequence(tx: &mut SqliteConnection, conversation: &str) -> Result<i64> {
    sqlx::query_scalar("SELECT coalesce(max(sequence),0) FROM messages WHERE conversation_id=?")
        .bind(conversation)
        .fetch_one(tx)
        .await
        .map_err(db)
}

/// Open the handover's cut for the manifest bindings in the switch's writer
/// transaction, after ownership moved to Core.
pub(crate) async fn open_handover_cut_in(
    tx: &mut SqliteConnection,
    account: &str,
    handover: &Handover,
    routes: &[(SendScope, String)],
) -> Result<()> {
    let mut cohort = Vec::with_capacity(routes.len());
    for (route, conversation) in routes {
        let member = handover
            .bindings
            .get(&route.binding_id)
            .ok_or(RuntimeStoreError::InvalidInput)?;
        let start = conversation_sequence(tx, conversation).await?;
        cohort.push(ExportCohort {
            route: route.clone(),
            legacy_thread: member.legacy_thread.clone(),
            producer_starts: BTreeMap::from([
                (LEGACY_OUTBOX.to_owned(), member.legacy_outbox),
                (LEGACY_REDISCOVERY.to_owned(), start),
                (CORE_PRODUCER.to_owned(), start),
            ]),
        });
    }
    open_whatsapp_export_cut_in(
        tx,
        account,
        handover.cut_generation,
        &handover.manifest_scope_sha256,
        &cohort,
    )
    .await
}

/// Whether the account's latest cut is the handover's: the same generation,
/// scope digest, bindings, Legacy threads and outbox starts. A restart while
/// Core owns the account re-checks the cut with this.
pub(crate) async fn handover_cut_matches_in(
    tx: &mut SqliteConnection,
    account: &str,
    handover: &Handover,
) -> Result<bool> {
    let latest: Option<i64> = sqlx::query_scalar(
        "SELECT max(cut_generation) FROM whatsapp_export_cuts WHERE account_id=?",
    )
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if latest != Some(handover.cut_generation)
        || sealed(tx, account, handover.cut_generation).await?
    {
        return Ok(false);
    }
    let (digest, cohort) = cut_in(tx, account, handover.cut_generation).await?;
    Ok(digest == handover.manifest_scope_sha256
        && cohort.iter().filter(|row| !core_chat(row)).count() == handover.bindings.len()
        && cohort.iter().filter(|row| !core_chat(row)).all(|row| {
            handover
                .bindings
                .get(&row.cohort.route.binding_id)
                .is_some_and(|member| {
                    member.legacy_thread == row.cohort.legacy_thread
                        && row.cohort.producer_starts.get(LEGACY_OUTBOX)
                            == Some(&member.legacy_outbox)
                })
        }))
}

/// The account's latest cut while it is open (not sealed).
pub(crate) async fn open_cut_in(
    tx: &mut SqliteConnection,
    account: &str,
) -> Result<Option<OpenCut>> {
    let Some(generation) = latest_cut(tx, account).await? else {
        return Ok(None);
    };
    if sealed(tx, account, generation).await? {
        return Ok(None);
    }
    let (_, cohort) = cut_in(tx, account, generation).await?;
    Ok(Some(OpenCut {
        generation,
        starts: cohort
            .into_iter()
            .map(|row| (row.cohort.route.binding_id, row.cohort.producer_starts))
            .collect(),
    }))
}

/// The owner and conversation of `binding` in the account's open cut
/// `generation`, if it is a cohort member.
pub(crate) async fn open_cut_member_in(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
    binding: &str,
) -> Result<Option<(String, String)>> {
    if latest_cut(tx, account).await? != Some(generation) || sealed(tx, account, generation).await?
    {
        return Ok(None);
    }
    let (_, cohort) = cut_in(tx, account, generation).await?;
    Ok(cohort
        .into_iter()
        .find(|row| row.cohort.route.binding_id == binding)
        .map(|row| (row.owner, row.conversation)))
}

/// Whether the account has never had an export cut.
pub(crate) async fn no_cut_in(tx: &mut SqliteConnection, account: &str) -> Result<bool> {
    Ok(latest_cut(tx, account).await?.is_none())
}

async fn latest_cut(tx: &mut SqliteConnection, account: &str) -> Result<Option<i64>> {
    sqlx::query_scalar("SELECT max(cut_generation) FROM whatsapp_export_cuts WHERE account_id=?")
        .bind(account)
        .fetch_one(tx)
        .await
        .map_err(db)
}

/// What a producer stamps into an export plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportContext {
    pub generation: i64,
    /// The conversation's latest message sequence now.
    pub latest_sequence: i64,
    pub starts: BTreeMap<String, i64>,
}

impl Store {
    /// The open cut's context for one cohort binding, if it is a member.
    pub async fn whatsapp_export_context(
        &self,
        account: &str,
        binding: &str,
    ) -> Result<Option<ExportContext>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some(cut) = open_cut_in(&mut tx, account).await? else {
            return Ok(None);
        };
        let Some(starts) = cut.starts.get(binding).cloned() else {
            return Ok(None);
        };
        let conversation: String = sqlx::query_scalar(
            "SELECT conversation_id FROM whatsapp_egress_bindings WHERE binding_id=?",
        )
        .bind(binding)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        Ok(Some(ExportContext {
            generation: cut.generation,
            latest_sequence: conversation_sequence(&mut tx, &conversation).await?,
            starts,
        }))
    }

    /// Every member of the account's open cut and its conversation.
    pub async fn whatsapp_export_cut_members(
        &self,
        account: &str,
    ) -> Result<Vec<(String, String)>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some(cut) = open_cut_in(&mut tx, account).await? else {
            return Ok(Vec::new());
        };
        let (_, cohort) = cut_in(&mut tx, account, cut.generation).await?;
        Ok(cohort
            .into_iter()
            .map(|row| (row.cohort.route.binding_id, row.conversation))
            .collect())
    }

    /// The account's open export cut, if any. Producers name it in every
    /// export plan.
    pub async fn whatsapp_open_export_cut(&self, account: &str) -> Result<Option<OpenCut>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        open_cut_in(&mut tx, account).await
    }
}

fn window(
    binding: &str,
    producer: &str,
    start: i64,
    through: i64,
    exports: BTreeSet<String>,
) -> std::result::Result<(ProducerFence, ProducerCoverage), SealRefusal> {
    let mut coverage = ProducerCoverage {
        binding_id: binding.to_owned(),
        producer: producer.to_owned(),
        through,
        source_digest: String::new(),
        exports,
    };
    coverage.source_digest = coverage
        .export_digest(start)
        .map_err(|_| "store_unavailable")?;
    Ok((
        ProducerFence {
            binding_id: binding.to_owned(),
            producer: producer.to_owned(),
            through,
            source_digest: coverage.source_digest.clone(),
        },
        coverage,
    ))
}

async fn planned_exports(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
    binding: &str,
    producer: &str,
) -> std::result::Result<BTreeSet<String>, SealRefusal> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT export_id FROM whatsapp_export_plans
         WHERE account_id=? AND cut_generation=? AND binding_id=? AND producer=?",
    )
    .bind(account)
    .bind(generation)
    .bind(binding)
    .bind(producer)
    .fetch_all(tx)
    .await
    .map_err(|_| "store_unavailable")?;
    Ok(rows.into_iter().collect())
}

/// The validated `legacy_rediscovery` plans of a cohort binding and the
/// window's end: the conversation's latest message sequence.
async fn rediscovery_window(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
    member: &CutBinding,
    start: i64,
) -> std::result::Result<(i64, BTreeSet<String>), SealRefusal> {
    let conversation = member.conversation.as_str();
    let latest = conversation_sequence(tx, conversation)
        .await
        .map_err(|_| "store_unavailable")?
        .max(start);
    let plans: Vec<String> = sqlx::query_scalar(
        "SELECT plan_json FROM whatsapp_export_plans
         WHERE account_id=? AND cut_generation=? AND binding_id=? AND producer=?",
    )
    .bind(account)
    .bind(generation)
    .bind(&member.cohort.route.binding_id)
    .bind(LEGACY_REDISCOVERY)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| "store_unavailable")?;
    let mut exports = BTreeSet::new();
    let mut through = latest;
    for json in plans {
        let plan: Plan = decode(&json).map_err(|_| "plan_invalid")?;
        // The source cursor is the conversation sequence the producer stamped
        // when it planned the export; it must lie after the cut.
        let cursor = plan.source.source_cursor;
        if cursor <= start {
            return Err("rediscovery_source_invalid");
        }
        through = through.max(cursor);
        exports.insert(plan.source.key.export_id);
    }
    Ok((through, exports))
}

/// The frozen producer windows of every cohort binding.
async fn windows(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
    cohort: &[CutBinding],
    handback: &Handback,
) -> std::result::Result<(Vec<ProducerFence>, Vec<ProducerCoverage>), SealRefusal> {
    let members = cohort
        .iter()
        .map(|row| row.cohort.route.binding_id.as_str())
        .collect();
    let handback = &linked_handback_in(tx, handback, &members)
        .await
        .map_err(|_| "store_unavailable")?;
    if handback.cut_generation != generation
        || handback.bindings.len() != cohort.iter().filter(|row| !core_chat(row)).count()
        || !handback.valid()
    {
        return Err("handback_mismatch");
    }
    let (mut fences, mut coverage) = (Vec::new(), Vec::new());
    for member in cohort {
        let route = &member.cohort.route;
        let binding = route.binding_id.as_str();
        for (producer, start) in &member.cohort.producer_starts {
            let (through, exports) = match producer.as_str() {
                LEGACY_OUTBOX if core_chat(member) => (*start, BTreeSet::new()),
                LEGACY_OUTBOX => {
                    let through = handback
                        .bindings
                        .get(binding)
                        .ok_or("handback_mismatch")?
                        .legacy_outbox;
                    if through != *start {
                        return Err("legacy_outbox_moved");
                    }
                    (through, BTreeSet::new())
                }
                CORE_PRODUCER => (
                    start + 1,
                    planned_exports(tx, account, generation, binding, producer).await?,
                ),
                LEGACY_REDISCOVERY => {
                    rediscovery_window(tx, account, generation, member, *start).await?
                }
                _ => return Err("producer_unknown"),
            };
            let (fence, window) = window(binding, producer, *start, through, exports)?;
            fences.push(fence);
            coverage.push(window);
        }
    }
    Ok((fences, coverage))
}

/// Seal the account's latest cut if it is not sealed yet, inside the
/// reversal's writer transaction or under its unchanged fence later. A
/// refusal writes nothing and leaves the transaction usable.
pub(crate) async fn seal_latest_cut_in(
    tx: &mut SqliteConnection,
    account: &str,
    handback: Option<&Handback>,
) -> Result<SealStatus> {
    let Some(generation) = latest_cut(tx, account).await? else {
        return Ok(SealStatus::NoCut);
    };
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT inventory_digest FROM whatsapp_reversal_inventories
         WHERE account_id=? AND cut_generation=?",
    )
    .bind(account)
    .bind(generation)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(digest) = stored {
        return Ok(SealStatus::Sealed { generation, digest });
    }
    let refused = |reason| SealStatus::Refused { generation, reason };
    let Some(handback) = handback else {
        return Ok(refused("handback_missing"));
    };
    let epoch: String = sqlx::query_scalar(
        "SELECT session_epoch FROM whatsapp_transport_accounts WHERE account_id=?",
    )
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let fenced_epoch: i64 = epoch.parse().map_err(|_| RuntimeStoreError::Unavailable)?;
    let (manifest, cohort) = cut_in(tx, account, generation).await?;
    sqlx::query("SAVEPOINT whatsapp_seal")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let attempt = match windows(tx, account, generation, &cohort, handback).await {
        Ok((fences, coverage)) => {
            seal_with_reason_in(
                tx,
                account,
                generation,
                &manifest,
                fenced_epoch,
                &fences,
                &coverage,
            )
            .await
        }
        Err(reason) => Err(reason),
    };
    let status = match attempt {
        Ok(sealed) => {
            sqlx::query("RELEASE whatsapp_seal")
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            SealStatus::Sealed {
                generation,
                digest: sealed.digest,
            }
        }
        Err("store_unavailable") => return Err(RuntimeStoreError::Unavailable),
        Err(reason) => {
            for statement in ["ROLLBACK TO whatsapp_seal", "RELEASE whatsapp_seal"] {
                sqlx::query(statement).execute(&mut *tx).await.map_err(db)?;
            }
            refused(reason)
        }
    };
    Ok(status)
}

/// The handback that repeats the cut's outbox starts: what a rollback
/// writes while the Legacy units stayed stopped.
pub(crate) async fn unchanged_handback_in(
    tx: &mut SqliteConnection,
    account: &str,
) -> Result<Option<Handback>> {
    let Some(generation) = latest_cut(tx, account).await? else {
        return Ok(None);
    };
    let (_, cohort) = cut_in(tx, account, generation).await?;
    let mut bindings = BTreeMap::new();
    for row in cohort.into_iter().filter(|row| !core_chat(row)) {
        let start = *row
            .cohort
            .producer_starts
            .get(LEGACY_OUTBOX)
            .ok_or(RuntimeStoreError::Conflict)?;
        bindings.insert(
            row.cohort.route.binding_id,
            crate::whatsapp::switch::HandbackBinding {
                legacy_outbox: start,
            },
        );
    }
    Ok(Some(Handback {
        cut_generation: generation,
        bindings,
    }))
}
