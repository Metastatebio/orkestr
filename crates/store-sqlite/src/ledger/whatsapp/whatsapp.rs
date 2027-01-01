//! WhatsApp footer rendering and the numbered references it advertises.
use super::{bind::names_request, rows::request, *};
use orkestr_v2_contracts::ledger::{WhatsappLedgerItem, WHATSAPP_LEDGER_ITEMS_MAX};
use serde::Serialize;

pub(super) const WEB_LINK: &str = "All open: app.orkestr.de › Needs you";
const HEADER: &str = "*Needs you here (";
const QUESTION_MAX: usize = 300;
const OPTION_LABEL_MAX: usize = 48;

#[derive(Debug, Serialize)]
pub struct WhatsappLedgerFooter {
    pub text: String,
    /// Never counted as numbered questions or included in answer binding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    /// The exact revisions whose WhatsApp answer forms were shown.
    pub items: Vec<WhatsappLedgerItem>,
}

impl Store {
    /// Read one conversation's current footer for an authenticated adapter.
    pub async fn ledger_whatsapp_footer(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        final_text: &str,
    ) -> Result<Option<WhatsappLedgerFooter>> {
        let mut tx = self.ledger_owner_scope(credential, owner, false).await?;
        let owner = owner.to_string();
        let scope = conversation;
        let conversation = scope.to_string();
        require_adapter(&mut tx, credential, &owner).await?;
        let footer = if enrollment::footer_enabled(&mut tx, &owner, &conversation).await? {
            let rows = sqlx::query(
                "SELECT * FROM ledger_requests
                 WHERE owner_id=? AND conversation_id=? AND state='open'
                   AND (expires_ms IS NULL OR expires_ms>?)
                   AND NOT EXISTS (SELECT 1 FROM ledger_goal_proposals p WHERE p.request_id=ledger_requests.id)
                   AND NOT EXISTS (SELECT 1 FROM ledger_request_sources s
                     WHERE s.owner_id=ledger_requests.owner_id AND s.request_id=ledger_requests.id
                       AND s.request_revision=ledger_requests.revision)
                   AND NOT EXISTS (SELECT 1 FROM ledger_work_attention a
                     WHERE a.owner_id=ledger_requests.owner_id AND a.request_id=ledger_requests.id
                       AND a.request_revision=ledger_requests.revision AND a.dormant_ms IS NOT NULL)
                 ORDER BY number",
            )
                .bind(&owner).bind(&conversation).bind(now_ms())
                .fetch_all(&mut *tx).await.map_err(unavailable)?;
            let requests = rows.iter().map(request).collect::<Result<Vec<_>>>()?;
            let requests = not_shown(&mut tx, &owner, &conversation, requests).await?;
            let mut footer = render(&requests, final_text);
            // Optional status must never prevent an answer or approval from
            // reaching the owner. Never include request text in the work list.
            if let Ok(Some(work)) = work_block(&mut tx, &owner, scope).await {
                footer
                    .get_or_insert_with(|| WhatsappLedgerFooter {
                        text: String::new(),
                        items: Vec::new(),
                        work: None,
                    })
                    .work = Some(work);
            }
            footer
        } else {
            None
        };
        tx.commit().await.map_err(unavailable)?;
        Ok(footer)
    }
}

/// Direction requests and recovery notices are visible via the web link.
pub(super) fn answerable(request: &LedgerRequest) -> bool {
    request.delivery != RequestDelivery::WebOnly
        && !request.request_key.starts_with("answer-held:")
        && !request.request_key.starts_with("answer-cut:")
        && matches!(
            request.kind,
            RequestKind::Approval | RequestKind::Choice | RequestKind::Information
        )
}

/// The requests whose current text no footer of this chat has shown yet: each
/// one is shown once; the open questions stay in the app and the daily list.
async fn not_shown(
    c: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    requests: Vec<LedgerRequest>,
) -> Result<Vec<LedgerRequest>> {
    let mut asked = Vec::with_capacity(requests.len());
    for request in &requests {
        let at: i64 = sqlx::query_scalar(
            "SELECT coalesce(max(occurred_ms),0) FROM ledger_events WHERE owner_id=? AND entity='request' AND entity_id=?
             AND entity_revision=? AND event IN ('request.opened','request.revised')",
        )
        .bind(owner)
        .bind(request.id.to_string())
        .bind(request.revision)
        .fetch_one(&mut *c)
        .await
        .map_err(unavailable)?;
        asked.push(at);
    }
    let Some(first) = asked.iter().min() else {
        return Ok(requests);
    };
    // A send knows whole seconds only: one of the same second does not count,
    // since a repeated question is better than a lost one.
    let footers: Vec<(i64, String)> = sqlx::query_as(
        "SELECT created_ms,json_extract(action_json,'$.text') FROM whatsapp_sends
         WHERE owner_id=? AND conversation_id=? AND created_ms>=? AND state NOT IN ('refused','terminal_unknown')
           AND instr(json_extract(action_json,'$.text'),?)>0",
    )
    .bind(owner)
    .bind(conversation)
    .bind(first)
    .bind(HEADER)
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    let shown = |request: &LedgerRequest, asked: i64| {
        let number = request.short_ref.trim_start_matches("R-");
        footers
            .iter()
            .filter(|(sent, _)| *sent >= asked)
            .filter_map(|(_, text)| text.rsplit_once(HEADER))
            .any(|(_, footer)| {
                footer.lines().any(|line| {
                    if answerable(request) {
                        line.split_once(" · ")
                            .is_some_and(|(shown, _)| shown == number)
                    } else {
                        line == WEB_LINK
                    }
                })
            })
    };
    Ok(requests
        .into_iter()
        .zip(asked)
        .filter(|(request, asked)| !shown(request, *asked))
        .map(|(request, _)| request)
        .collect())
}

fn render(requests: &[LedgerRequest], final_text: &str) -> Option<WhatsappLedgerFooter> {
    let normalized = question_words(final_text);
    let mut items = Vec::new();
    let mut lines = Vec::new();
    let mut web_only = false;
    for request in requests {
        let number = parse_request_ref(&request.short_ref)?;
        let question = question_words(&request.question);
        if names_request(final_text, &request.short_ref)
            || (question != "  " && normalized.contains(&question))
        {
            continue;
        }
        if !answerable(request) {
            web_only = true;
            continue;
        }
        if items.len() == WHATSAPP_LEDGER_ITEMS_MAX {
            continue;
        }
        let options = options(request);
        let attribution = if request.asked_by_coordinator {
            " · asked by coordinator"
        } else {
            ""
        };
        let question = short_line(&request.question, QUESTION_MAX);
        let line = format!("{number}{attribution} · {question} {options}");
        lines.push(line.trim_end().to_owned());
        items.push(WhatsappLedgerItem {
            number,
            revision: request.revision,
        });
    }
    if lines.is_empty() && !web_only {
        return None;
    }
    if requests.len() > WHATSAPP_LEDGER_ITEMS_MAX || web_only {
        lines.push(WEB_LINK.into());
    }
    Some(WhatsappLedgerFooter {
        work: None,
        text: format!("—\n{HEADER}{})*\n{}", requests.len(), lines.join("\n")),
        items,
    })
}

/// What a choice offers, on one line.
pub(super) fn options(request: &LedgerRequest) -> String {
    let option = |option: &RequestOption| {
        if option.key.eq_ignore_ascii_case(&option.label) {
            option.key.clone()
        } else {
            let label = short_line(&option.label, OPTION_LABEL_MAX);
            format!("{}) {label}", option.key)
        }
    };
    let options: Vec<_> = request.options.iter().map(option).collect();
    options.join(" / ")
}

pub(super) fn question_words(text: &str) -> String {
    let words = text
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    format!(" {} ", words.to_lowercase())
}

pub(super) fn short_line(text: &str, max_chars: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line,
    }
}

async fn work_block(
    c: &mut SqliteConnection,
    owner: &str,
    scope: &ConversationId,
) -> Result<Option<String>> {
    task_center::visible_conversation(c, owner, scope).await?;
    let here = scope.to_string();
    let now = now_ms();
    let page = goals::list(c, owner, &here, now).await?;
    let rows = super::thread_work::read(c, owner, &here, now, &page.goals).await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let lines = rows
        .iter()
        .map(ThreadWork::line)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Some(format!("—\n*This thread*\n{lines}")))
}

pub(super) async fn require_adapter(
    c: &mut SqliteConnection,
    credential: &str,
    owner: &str,
) -> Result<()> {
    let adapter: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM auth_sessions WHERE token_hash=? AND owner_id=? AND kind IN ('machine','service_browser'))",
        )
        .bind(crate::digest(credential))
        .bind(owner)
        .fetch_one(c)
        .await
        .map_err(unavailable)?;
    if !adapter {
        return Err(ResourceError::Unauthorized);
    }
    Ok(())
}
