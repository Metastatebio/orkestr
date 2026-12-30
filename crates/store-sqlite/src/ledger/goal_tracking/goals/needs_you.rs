//! Once a day one short list of what waits for the owner, written by Core from its
//! records. It goes to the chat of the weekly overview and is sent in the same way.
use super::{
    read::{self, LINKED_PAUSE},
    weekly::{short, written},
    *,
};
use crate::{
    ledger::{needs_you_chat, query, system_limits, task_center::visible},
    timers::zoned,
};
use orkestr_v2_contracts::ledger::RequestState;
use std::collections::HashSet;

/// 18:00 in the zone of the setting.
const MINUTE_OF_DAY: u16 = 18 * 60;
/// Later the same evening no list is written: a new question was just asked in its chat.
const WRITE_MS: i64 = 30 * 60 * 1000;
/// A list that waited longer for WhatsApp could name what is answered by now.
const SEND_MS: i64 = 4 * 60 * 60 * 1000;
const NAMED: usize = 12;

fn due(setting: &WeeklyOverview, now: i64) -> Result<Option<String>> {
    let start = zoned::next(&setting.timezone, None, MINUTE_OF_DAY, now - WRITE_MS)
        .map_err(|_| ResourceError::Invalid)?;
    let (day, end) = (read::owner_date(start), start + SEND_MS);
    Ok((start <= now).then(|| format!("{WEEKLY_OVERVIEW_KEY}needs-you:{day}:{end}")))
}

/// Key and text of today's list, if it is due, not written yet and says something that
/// the last one did not. Reads only.
pub(crate) async fn draft_needs_you(
    c: &mut Conn,
    owner: &OwnerId,
    setting: &WeeklyOverview,
    list_link: &str,
    now: i64,
) -> Result<Option<(String, String)>> {
    let Some(key) = due(setting, now)? else {
        return Ok(None);
    };
    let owner = owner.to_string();
    if written(c, &owner, &key).await? {
        return Ok(None);
    }
    let Some(text) = compose(&open(c, &owner, now).await?, list_link)? else {
        return Ok(None);
    };
    let last: Option<String> = sqlx::query_scalar(
        "SELECT text FROM conversation_posts WHERE owner_id=? AND request_key GLOB ?
         ORDER BY created_ms DESC LIMIT 1",
    )
    .bind(&owner)
    .bind(format!("{WEEKLY_OVERVIEW_KEY}needs-you:*"))
    .fetch_optional(c)
    .await
    .map_err(unavailable)?;
    let known: HashSet<_> = last.iter().flat_map(|text| text.lines()).collect();
    let news = text.lines().any(|line| !known.contains(line));
    Ok(news.then_some((key, text)))
}

/// The day makes a later stop a new line.
fn stopped_line(last: i64) -> String {
    let day = read::owner_date(last);
    format!("automatic work has stopped after too many tries, the last on {day}. Write \"continue\" in that chat if it should go on.")
}

/// Chat and text of every open question, the earliest deadline first. Then the chats whose
/// automatic work is stopped by its limit. Then what blocks an active goal on the owner, unless
/// the blocker names an open question of its chat (R-12). A goal that waits for a later date is
/// left out.
async fn open(c: &mut Conn, owner: &str, now: i64) -> Result<Vec<(String, String)>> {
    let answered = needs_you_chat::answered(c, owner, None).await?;
    let cards = query::needs_you(c, owner, query::DEADLINE_FIRST, &answered, None).await?;
    let (mut items, mut asked) = (Vec::new(), HashSet::new());
    for card in cards {
        let request = card.request;
        if request.state == RequestState::Open
            && request.expires_ms.is_none_or(|end| end > now)
            && !system_limits::chat_decides(&request.request_key)
        {
            asked.insert((request.conversation_id.to_string(), request.short_ref));
            let chat = card.conversation_title.unwrap_or_default();
            items.push((chat, request.question));
        }
    }
    let stopped = system_limits::stopped(c, owner).await?;
    items.extend(
        stopped
            .into_iter()
            .map(|(chat, last)| (chat, stopped_line(last))),
    );
    let goals: Vec<(String, String, String)> = sqlx::query_as(&visible(&format!(
        "SELECT g.conversation_id,v.name,g.state
         FROM ledger_goals g JOIN visible v ON v.conversation_id=g.conversation_id
         JOIN ledger_enrollments n ON n.owner_id=g.owner_id AND n.conversation_id=g.conversation_id
         WHERE g.owner_id=?1 AND json_extract(g.state,'$.status')='active' AND NOT ({LINKED_PAUSE})
           AND NOT EXISTS(SELECT 1 FROM ledger_work_fields w WHERE w.owner_id=?1
             AND w.goal_id=g.id AND json_extract(w.fields,'$.next_check.date')>?2)
         ORDER BY v.name,g.id"
    )))
    .bind(owner)
    .bind(read::owner_date(now))
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    for (id, chat, state) in goals {
        let state: GoalState = serde_json::from_str(&state).map_err(unavailable)?;
        for blocker in &state.blockers {
            let mut words = blocker
                .text()
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-');
            if matches!(blocker, GoalBlocker::Named(b) if b.on() == Some(BlockedOn::Owner))
                && !words.any(|word| asked.contains(&(id.clone(), word.to_owned())))
            {
                items.push((chat.clone(), blocker.text().to_owned()));
            }
        }
    }
    Ok(items)
}

/// `None` when nothing is open.
fn compose(items: &[(String, String)], list_link: &str) -> Result<Option<String>> {
    if items.is_empty() {
        return Ok(None);
    }
    let mut lines = vec!["*Waiting for you*".to_owned()];
    let named = items.iter().take(NAMED);
    lines.extend(named.map(|(chat, text)| format!("- {}: {}", short(chat, 80), short(text, 200))));
    if items.len() > NAMED {
        lines.push(format!("+{} more", items.len() - NAMED));
    }
    lines.push("Answer in that chat in your own words. A clear yes is enough.".into());
    lines.push(format!("List: {list_link}"));
    let text = lines.join("\n");
    orkestr_v2_contracts::valid_post_text(&text)
        .then_some(Some(text))
        .ok_or(ResourceError::Invalid)
}

#[cfg(test)]
#[path = "needs_you_tests.rs"]
mod tests;
