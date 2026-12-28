//! Owner conversation sidebar: conversations in one activity-ordered list with previews, unread
//! counts and live activity, forward-only read marks and import lineage.
//! Retires: W4-07 (names, groups and parents from the older runtime's saved registry)

use crate::archived_history_http::owner_credential;
use crate::sidebar_v1::V1Thread;
use crate::*;
use axum::extract::{
    rejection::{JsonRejection, QueryRejection},
    Path, Query,
};
use orkestr_v2_contracts::runtime::RunState;
use orkestr_v2_contracts::ExecutionWindowStatus;
use orkestr_v2_store_sqlite::{archive_conflicts, ResourceError, SidebarConversation};
use std::collections::HashMap;

use projection::{apply_visibility, compose};

#[cfg(test)]
use std::collections::BTreeSet;

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/sidebar", get(read))
        .route("/api/v2/sidebar/read", axum::routing::put(mark_read))
        .route(
            "/api/v2/sidebar/visibility",
            axum::routing::put(set_visibility),
        )
        .route(
            "/api/v2/conversations/{id}/archive",
            get(archive_state).post(archive),
        )
        .route(
            "/api/v2/conversations/{id}/lineage",
            axum::routing::put(record_lineage),
        )
}

fn invalid() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "invalid_sidebar_request",
        "Invalid sidebar request",
    )
}
fn unavailable() -> Error {
    Error(
        StatusCode::SERVICE_UNAVAILABLE,
        "sidebar_unavailable",
        "Conversation sidebar unavailable",
    )
}
fn failure(error: ResourceError) -> Error {
    match error {
        ResourceError::Invalid => invalid(),
        ResourceError::Unauthorized => unauthorized(),
        ResourceError::NotFound => {
            Error(StatusCode::NOT_FOUND, "not_found", "Conversation not found")
        }
        ResourceError::Conflict("lineage_conflict") => Error(
            StatusCode::CONFLICT,
            "lineage_conflict",
            "A different lineage is already recorded",
        ),
        ResourceError::Conflict(code @ archive_conflicts::REPLY_SENDING) => Error(
            StatusCode::CONFLICT,
            code,
            "Not archived: a reply is just being sent. Try again in a minute.",
        ),
        ResourceError::Conflict(code @ archive_conflicts::REPLY_DISCONNECTED) => Error(
            StatusCode::CONFLICT,
            code,
            "Not archived: WhatsApp is disconnected and a reply is only partly sent. Try again once WhatsApp is connected.",
        ),
        ResourceError::Conflict(code @ archive_conflicts::REPLY_HELD) => Error(
            StatusCode::CONFLICT,
            code,
            "Not archived: sending in this chat is held and a reply is only partly sent. Its remaining parts have to go out first.",
        ),
        ResourceError::Conflict(code @ archive_conflicts::ARCHIVED_CONFLICT) => {
            Error(StatusCode::CONFLICT, code, "This chat is archived.")
        }
        ResourceError::Conflict(_) => Error(
            StatusCode::CONFLICT,
            "lineage_source_not_imported",
            "The source thread is not imported into this conversation",
        ),
        ResourceError::Unavailable => unavailable(),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(1)
        .max(1)
}

/// Native input to [`compose`]: the store row and its live runtime state.
pub(crate) struct Native {
    pub row: SidebarConversation,
    pub activity: SidebarActivity,
}

fn active(state: &RunState) -> bool {
    matches!(
        state,
        RunState::Starting | RunState::Running | RunState::CancelRequested
    )
}
fn running(phase: ExecutionPhase) -> bool {
    matches!(
        phase,
        ExecutionPhase::Starting | ExecutionPhase::Running | ExecutionPhase::CancelRequested
    )
}

/// Live state from durable rows: the window, the Fast and Deep roles and the
/// Worker runs. Closed or absent windows are idle without further reads.
pub(crate) fn activity(live: &LiveConversation) -> SidebarActivity {
    let window = live.window.as_ref().map(|w| w.state);
    SidebarActivity {
        fast: live.fast.as_ref().is_some_and(|r| running(r.phase)),
        // An opening window has admitted work whose Deep turn is starting.
        deep: live.deep.as_ref().is_some_and(|r| running(r.phase))
            || window == Some(ExecutionWindowState::Opening),
        workers: live.workers.iter().filter(|w| active(&w.state)).count() as u32,
    }
}

/// Conversation id -> the live V1 thread whose binding delegates its runtime
/// to it by id (V1 `remoteThreadId`). Covers delegated chats that have no
/// recorded lineage yet.
pub(crate) fn delegations(threads: &[V1Thread]) -> HashMap<uuid::Uuid, String> {
    let mut out = HashMap::new();
    for thread in threads.iter().filter(|t| !t.retired) {
        if let Some(conversation) = thread.delegated_conversation() {
            out.entry(conversation).or_insert_with(|| thread.id.clone());
        }
    }
    out
}

/// The V1 thread a conversation stands for: its durable lineage, its import
/// or provisioning source, else the V1 thread delegated to it.
pub(crate) fn linked_thread(
    row: &SidebarConversation,
    delegated: &HashMap<uuid::Uuid, String>,
) -> Option<String> {
    row.lineage
        .as_ref()
        .map(|l| l.source_thread_id.clone())
        .or_else(|| row.source_thread_id.clone())
        .or_else(|| delegated.get(&row.conversation_id.0).cloned())
        .filter(|t| valid_v1_thread_id(t))
}

mod projection {
    //! Compose and filter a sidebar page from already-loaded conversation data.

    use super::{delegations, linked_thread, Native};
    use crate::sidebar_v1::V1Thread;
    use crate::*;
    use std::collections::{BTreeSet, HashMap, HashSet};

    /// Build the page. Pure: every input was read before.
    pub(super) fn compose(
        native: Vec<Native>,
        threads: &[V1Thread],
        truncated: bool,
        observed_at_ms: i64,
    ) -> SidebarPage {
        let registry: HashMap<&str, &V1Thread> =
            threads.iter().map(|t| (t.id.as_str(), t)).collect();
        let delegated = delegations(threads);
        // V1 thread -> native entry it was imported into or delegated to.
        let mut imported: HashMap<String, String> = HashMap::new();
        for n in &native {
            if let Some(thread) = linked_thread(&n.row, &delegated) {
                imported
                    .entry(thread)
                    .or_insert_with(|| format!("v2:{}", n.row.conversation_id));
            }
        }
        let mut entries: Vec<(SidebarEntry, Option<String>)> = Vec::new();
        for n in native {
            let row = n.row;
            let thread = linked_thread(&row, &delegated);
            let whatsapp = thread
                .as_deref()
                .and_then(|t| registry.get(t))
                .and_then(|record| record.whatsapp_group());
            // Durable lineage first; the V1 registry fills a link not yet recorded.
            let parent = row
                .lineage
                .as_ref()
                .and_then(|l| l.source_parent_thread_id.clone())
                .or_else(|| {
                    let record = registry.get(thread.as_deref()?)?;
                    (record.kind.as_deref() != Some("task-agent"))
                        .then(|| record.parent.clone())
                        .flatten()
                });
            let last = [
                row.last_event_at.as_deref(),
                row.last_archived_at.as_deref(),
            ]
            .into_iter()
            .flatten()
            .filter_map(crate::live_map::timestamp_ms)
            .filter(|t| *t > 0)
            .max();
            let preview = row
                .preview
                .as_ref()
                .and_then(|(author, text)| sidebar_v1::preview(*author, text));
            entries.push((
                SidebarEntry {
                    key: format!("v2:{}", row.conversation_id),
                    source: SidebarSource::V2,
                    name: sidebar_v1::display(&row.name, SIDEBAR_NAME_MAX),
                    conversation_id: Some(row.conversation_id),
                    v1_thread_id: thread,
                    parent_key: None,
                    last_activity_ms: last,
                    preview,
                    unread: row.unread,
                    activity: n.activity,
                    read_only: false,
                    coordinator: false,
                    read_marker: row.sequence.max(0),
                    whatsapp,
                    hidden: false,
                },
                parent,
            ));
        }
        let keys: HashSet<String> = entries.iter().map(|(e, _)| e.key.clone()).collect();
        let mut out: Vec<SidebarEntry> = entries
            .into_iter()
            .map(|(mut entry, parent)| {
                entry.parent_key = parent
                    .and_then(|p| imported.get(&p).cloned())
                    .filter(|p| *p != entry.key && keys.contains(p));
                entry
            })
            .collect();
        out.sort_by(|a, b| {
            b.last_activity_ms
                .cmp(&a.last_activity_ms)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.key.cmp(&b.key))
        });
        let truncated = truncated || out.len() > SIDEBAR_MAX_ENTRIES;
        out.truncate(SIDEBAR_MAX_ENTRIES);
        // A parent cut by truncation leaves its children at the top level.
        let kept: HashSet<String> = out.iter().map(|e| e.key.clone()).collect();
        for entry in &mut out {
            if entry.parent_key.as_ref().is_some_and(|p| !kept.contains(p)) {
                entry.parent_key = None;
            }
        }
        SidebarPage {
            schema_version: 1,
            observed_at_ms,
            v1_status: SidebarV1Status::Ready,
            entries: out,
            truncated,
            hidden_count: 0,
            main_goals: Default::default(),
        }
    }

    /// Marks the entries the owner hid as system chats, and their sub-chats.
    /// An entry is hidden by its own key or by the V1 thread it stands for
    /// (`v1:<thread>`), so a hidden V1 chat stays hidden after it moves to V2.
    /// Without `include`, hidden entries leave the page and are only counted.
    pub(super) fn apply_visibility(
        page: &mut SidebarPage,
        hidden: &BTreeSet<String>,
        include: bool,
    ) {
        let own = |e: &SidebarEntry| {
            hidden.contains(&e.key)
                || e.v1_thread_id
                    .as_ref()
                    .is_some_and(|t| hidden.contains(&format!("v1:{t}")))
        };
        let parents: HashMap<String, Option<String>> = page
            .entries
            .iter()
            .map(|e| (e.key.clone(), e.parent_key.clone()))
            .collect();
        let marked: HashSet<String> = page
            .entries
            .iter()
            .filter(|e| own(e))
            .map(|e| e.key.clone())
            .collect();
        for entry in &mut page.entries {
            // Bounded walk up the parent chain (parent links may form a cycle).
            let mut key = Some(entry.key.clone());
            for _ in 0..16 {
                let Some(current) = key else { break };
                if marked.contains(&current) {
                    entry.hidden = true;
                    break;
                }
                key = parents.get(&current).cloned().flatten();
            }
        }
        page.hidden_count = page.entries.iter().filter(|e| e.hidden).count() as u32;
        if !include {
            page.entries.retain(|e| !e.hidden);
        }
    }
}

/// Conversations with an open window, read once for the page: windows are a
/// tiny live set, and a read per listed conversation scaled with the sidebar.
/// A failed read leaves every row idle for this response, as a failed
/// per-conversation read did.
async fn open_windows(
    state: &AppState,
    credential: &str,
) -> HashMap<ConversationId, ExecutionWindowStatus> {
    state
        .store
        .unresolved_execution_windows_authenticated(credential)
        .await
        .map(|windows| {
            windows
                .into_iter()
                .map(|w| (w.conversation_id.clone(), w))
                .collect()
        })
        .unwrap_or_default()
}

/// Live state of a conversation with an open window (roles and Workers).
async fn native_activity(
    state: &AppState,
    owner: &OwnerId,
    credential: &str,
    row: &SidebarConversation,
    window: ExecutionWindowStatus,
) -> SidebarActivity {
    #[cfg(test)]
    tests::LIVE_ROW_READS.with(|reads| reads.set(reads.get() + 1));
    let summary = ConversationSummary {
        conversation_id: row.conversation_id.clone(),
        name: row.name.clone(),
        scope: Scope::Global,
        last_sequence: row.sequence,
    };
    let deep = state
        .store
        .execution_status(owner, &row.conversation_id)
        .await;
    activity(
        &crate::live_map::native::conversation(
            state,
            owner,
            credential,
            summary,
            Ok(Some(window)),
            deep,
        )
        .await,
    )
}

async fn activities(
    state: &AppState,
    owner: &OwnerId,
    credential: &str,
    rows: &[SidebarConversation],
) -> Vec<SidebarActivity> {
    let started = std::time::Instant::now();
    let mut open = open_windows(state, credential).await;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let activity = match open.remove(&row.conversation_id) {
            Some(window) => native_activity(state, owner, credential, row, window).await,
            None => SidebarActivity::default(),
        };
        out.push(activity);
    }
    crate::observability::span("db_activity", started);
    out
}

async fn registry(state: &AppState) -> Arc<Vec<V1Thread>> {
    match &state.desktop_broker {
        Some(broker) => state.sidebar_v1.registry(broker).await.unwrap_or_default(),
        None => Default::default(),
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SidebarQuery {
    /// List hidden system chats too (each with `hidden: true`).
    #[serde(default)]
    include_hidden: bool,
    #[serde(default)]
    include_goals: bool,
}

pub(crate) async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<SidebarQuery>, QueryRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let Query(query) = query.map_err(|_| invalid())?;
    let list = async {
        let started = std::time::Instant::now();
        let list = state
            .store
            .sidebar_conversations(&credential, &owner)
            .await
            .map_err(failure);
        crate::observability::span("db_list", started);
        list
    };
    let (list, threads) = tokio::try_join!(list, async { Ok(registry(&state).await) })?;
    let activity = activities(&state, &owner, &credential, &list.conversations).await;
    let native = list
        .conversations
        .into_iter()
        .zip(activity)
        .map(|(row, activity)| Native { row, activity })
        .collect();
    let mut page = compose(native, &threads, list.truncated, now_ms());
    apply_visibility(&mut page, &list.hidden, query.include_hidden);
    if let Some(id) = state.store.working_coordinator().await {
        if let Some(entry) = page
            .entries
            .iter_mut()
            .find(|row| !row.hidden && row.conversation_id.as_ref() == Some(&id))
        {
            entry.coordinator = true;
            entry.activity.deep = true;
        }
    }
    if query.include_goals && headers.contains_key(header::COOKIE) {
        let visible = page
            .entries
            .iter()
            .filter(|row| !row.hidden)
            .filter_map(|row| row.conversation_id.clone())
            .collect::<Vec<_>>();
        page.main_goals = state
            .store
            .sidebar_goal_previews(&credential, &owner, &visible)
            .await
            .unwrap_or_default();
    }
    if !page.is_valid() {
        return Err(unavailable());
    }
    Ok(Json(page).into_response())
}

pub(crate) async fn mark_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<SidebarReadMark>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let Json(mark) = body.map_err(|_| invalid())?;
    let key = SidebarKey::parse(&mark.key)
        .filter(|key| mark.is_valid() && matches!(key, SidebarKey::V2(_)))
        .ok_or_else(invalid)?;
    let marker = state
        .store
        .mark_sidebar_read(&credential, &owner, &key, mark.marker)
        .await
        .map_err(failure)?;
    Ok(Json(SidebarReadMark {
        key: key.to_string(),
        marker,
    })
    .into_response())
}

/// Hide a sidebar entry as a system chat, or show it again. Visibility only:
/// the chat keeps running, keeps its WhatsApp binding and opens by its URL.
pub(crate) async fn set_visibility(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<SidebarVisibility>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let Json(request) = body.map_err(|_| invalid())?;
    let key = SidebarKey::parse(&request.key)
        .filter(|_| request.is_valid())
        .ok_or_else(invalid)?;
    let changed = state
        .store
        .set_sidebar_hidden(
            &credential,
            &owner,
            &key,
            request.hidden,
            request.reason.as_deref(),
        )
        .await
        .map_err(failure)?;
    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "key": key.to_string(),
            "hidden": request.hidden,
            "changed": changed,
        })),
    )
        .into_response())
}

fn conversation_id(id: &str) -> Result<ConversationId, Error> {
    Uuid::parse_str(id)
        .ok()
        .filter(|id| !id.is_nil())
        .map(ConversationId)
        .ok_or_else(invalid)
}

pub(crate) async fn archive_state(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ConversationArchive>, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    state
        .store
        .conversation_archive(&credential, &owner, &conversation_id(&id)?)
        .await
        .map(Json)
        .map_err(failure)
}

/// Archive a chat for good: WhatsApp link off, timers stopped, out of the
/// list. Only the owner's own password sign-in may: a service session or a
/// machine token is refused.
pub(crate) async fn archive(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ConversationArchive>, Error> {
    let credential = crate::browser::password_session(&state, &headers).await?;
    let owner = crate::owner(&state, &headers).await?;
    let conversation = conversation_id(&id)?;
    let value = state
        .store
        .archive_conversation(&credential, &owner, &conversation)
        .await
        .map_err(failure)?;
    if let Some(egress) = state.whatsapp_leaf.as_ref().and_then(|leaf| leaf.egress()) {
        egress.remove_conversation(&conversation);
    }
    Ok(Json(value))
}

pub(crate) async fn record_lineage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<ConversationLineage>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let conversation = conversation_id(&id)?;
    let Json(lineage) = body.map_err(|_| invalid())?;
    let inserted = state
        .store
        .record_conversation_lineage(&credential, &owner, &conversation, &lineage)
        .await
        .map_err(failure)?;
    Ok((
        if inserted {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(lineage),
    )
        .into_response())
}

#[cfg(test)]
#[path = "sidebar_http_tests.rs"]
pub(crate) mod tests;
