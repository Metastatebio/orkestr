//! The cut cohort Core opens when it takes an account.
//!
//! Every send belongs to a plan of the account's open cut, and every plan
//! names one of the binding's producers and a cursor after its start:
//!
//! - `legacy_outbox`: the previous sender's export sequence at the handover.
//!   Core plans nothing for it; a start re-checks it against the handover.
//! - `legacy_rediscovery`: timer and ledger finals, web mirrors and answers,
//!   thread-ask answers. The cursor is the source message's sequence.
//! - `core`: every other output, with the cursor `start + 1`.
//!
//! The last two start at the conversation's latest message sequence at the
//! switch (the egress policy's switch point).
use super::{
    plan::{cut_in, sealed, CutBinding},
    *,
};
use crate::whatsapp::switch::Handover;
use std::collections::BTreeMap;

pub const LEGACY_OUTBOX: &str = "legacy_outbox";
pub const LEGACY_REDISCOVERY: &str = "legacy_rediscovery";
pub const CORE_PRODUCER: &str = "core";
/// A chat created while Core owns the account joins the open cut under this
/// thread prefix, which no handover names.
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
