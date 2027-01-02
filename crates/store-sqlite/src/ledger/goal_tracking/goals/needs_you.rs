//! Once a day one short list of what waits for the owner, written by Core from its
//! records. It goes to the chat of the weekly overview and is sent in the same way.
use super::{
    read::{self, LINKED_PAUSE},
    weekly::{short, written},
    *,
};
use crate::{
    ledger::{
        needs_you_chat, query, system_limits,
        task_center::visible,
        whatsapp::{answerable, one_line, options},
    },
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
/// Characters of a text, each next one for a list that is still too long for a post.
const TEXT_MAX: [usize; 3] = [usize::MAX, 600, 200];
/// An open question is listed again after three days, also when nothing is new. The two
/// hours allow for the time of writing and a change of the clock.
const AGAIN_MS: i64 = (3 * 24 - 2) * 60 * 60 * 1000;
pub(crate) const HEADER: &str = "*Waiting for you*";

/// The request keys of the posts with this list. Only Core writes them.
pub(crate) fn list_keys() -> String {
    format!("{WEEKLY_OVERVIEW_KEY}needs-you:*")
}

/// One wait of a chat.
struct Item {
    question: bool,
    /// Of a question that a WhatsApp message can answer.
    number: Option<i64>,
    chat: String,
    text: String,
    /// Of a question: what it offers.
    choices: String,
}

fn due(setting: &WeeklyOverview, now: i64) -> Result<Option<String>> {
    let start = zoned::next(&setting.timezone, None, MINUTE_OF_DAY, now - WRITE_MS)
        .map_err(|_| ResourceError::Invalid)?;
    let (day, end) = (read::owner_date(start), start + SEND_MS);
    Ok((start <= now).then(|| format!("{WEEKLY_OVERVIEW_KEY}needs-you:{day}:{end}")))
}

/// Key and text of today's list, if it is due, not written yet and says something that
/// the last one did not, or if a question is open and the last one is three days old.
/// Reads only.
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
    let mut items = open(c, &owner, now).await?;
    shorten(c, &owner, setting, &mut items).await?;
    let Some(text) = compose(&items, list_link)? else {
        return Ok(None);
    };
    let last: Option<(String, i64)> = sqlx::query_as(
        "SELECT text,created_ms FROM conversation_posts WHERE owner_id=? AND request_key GLOB ?
         ORDER BY created_ms DESC LIMIT 1",
    )
    .bind(&owner)
    .bind(list_keys())
    .fetch_optional(c)
    .await
    .map_err(unavailable)?;
    let known: HashSet<_> = last.iter().flat_map(|(text, _)| text.lines()).collect();
    let news = text.lines().any(|line| !known.contains(line));
    let again = items.iter().any(|item| item.question)
        && last.is_some_and(|(_, written)| now - written >= AGAIN_MS);
    Ok((news || again).then_some((key, text)))
}

/// The day makes a later stop a new line.
fn stopped_line(last: i64) -> String {
    let day = read::owner_date(last);
    format!("automatic work has stopped after too many tries, the last on {day}. Write \"continue\" in that chat if it should go on.")
}

/// Number, chat and text of every open question, the earliest deadline first. Then the chats whose
/// automatic work is stopped by its limit. Then what blocks an active goal on the owner, unless
/// the blocker names an open question of its chat (R-12). A goal that waits for a later date is
/// left out.
async fn open(c: &mut Conn, owner: &str, now: i64) -> Result<Vec<Item>> {
    let answered = needs_you_chat::answered(c, owner, None).await?;
    let cards = query::needs_you(c, owner, query::DEADLINE_FIRST, &answered, None).await?;
    let (mut items, mut asked) = (Vec::new(), HashSet::new());
    for card in cards {
        let request = card.request;
        if request.state == RequestState::Open
            && request.expires_ms.is_none_or(|end| end > now)
            && !system_limits::chat_decides(&request.request_key)
        {
            let number = parse_request_ref(&request.short_ref).filter(|_| answerable(&request));
            let choices = options(&request);
            let text = one_line(&request.question);
            asked.insert((request.conversation_id.to_string(), request.short_ref));
            let chat = card.conversation_title.unwrap_or_default();
            items.push(Item {
                question: true,
                number,
                chat,
                text,
                choices,
            });
        }
    }
    let stopped = system_limits::stopped(c, owner).await?;
    items.extend(stopped.into_iter().map(|(chat, last)| Item {
        question: false,
        number: None,
        chat,
        text: stopped_line(last),
        choices: String::new(),
    }));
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
                items.push(Item {
                    question: false,
                    number: None,
                    chat: chat.clone(),
                    text: one_line(blocker.text()),
                    choices: String::new(),
                });
            }
        }
    }
    Ok(items)
}

/// The name of a chat without the prefix of the replies in front ("name:" and "name-chat").
fn short_name<'a>(name: &'a str, prefix: &str) -> &'a str {
    let rest = name
        .split_at_checked(prefix.len())
        .filter(|(start, _)| start.eq_ignore_ascii_case(prefix))
        .and_then(|(_, rest)| rest.strip_prefix('-'));
    rest.filter(|rest| !rest.trim().is_empty()).unwrap_or(name)
}

/// Chats are often named after the assistant, as the replies on WhatsApp are. The list
/// leaves that out where the rest still means one chat of the owner.
async fn shorten(
    c: &mut Conn,
    owner: &str,
    setting: &WeeklyOverview,
    items: &mut [Item],
) -> Result<()> {
    let prefix: Option<String> = sqlx::query_scalar(
        "SELECT reply_prefix FROM whatsapp_egress_policies
         WHERE owner_id=? AND conversation_id=? AND reply_prefix IS NOT NULL
         ORDER BY updated_ms DESC,binding_id LIMIT 1",
    )
    .bind(owner)
    .bind(setting.conversation.to_string())
    .fetch_optional(&mut *c)
    .await
    .map_err(unavailable)?;
    let prefix = prefix.unwrap_or_default();
    let prefix = prefix.trim().trim_end_matches(':');
    if prefix.is_empty() {
        return Ok(());
    }
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM conversation_directory WHERE owner_id=?")
            .bind(owner)
            .fetch_all(c)
            .await
            .map_err(unavailable)?;
    let folded = |name: &str| short_name(name, prefix).to_lowercase();
    for item in items {
        let name = folded(&item.chat);
        if names.iter().filter(|other| folded(other) == name).count() == 1 {
            item.chat = short_name(&item.chat, prefix).to_owned();
        }
    }
    Ok(())
}

/// `None` when nothing is open. The texts are whole, unless the list would be too long
/// for a post.
fn compose(items: &[Item], list_link: &str) -> Result<Option<String>> {
    if items.is_empty() {
        return Ok(None);
    }
    TEXT_MAX
        .into_iter()
        .map(|max| write(items, list_link, max))
        .find(|text| orkestr_v2_contracts::valid_post_text(text))
        .map(Some)
        .ok_or(ResourceError::Invalid)
}

fn write(items: &[Item], list_link: &str, text_max: usize) -> String {
    let mut lines = vec![HEADER.to_owned()];
    let named = &items[..items.len().min(NAMED)];
    lines.extend(named.iter().map(|item| {
        let number = item.number.map(|number| format!("{number} ·"));
        let mark = number.as_deref().unwrap_or("-");
        let (chat, text) = (short(&item.chat, 80), short(&item.text, text_max));
        format!("{mark} {chat}: {text} {}", item.choices)
            .trim_end()
            .to_owned()
    }));
    if items.len() > NAMED {
        lines.push(format!("+{} more", items.len() - NAMED));
    }
    let numbered = named.iter().filter(|item| item.number.is_some()).count();
    // Each on its own line: a list that only got shorter says nothing new.
    let mut how = String::new();
    if numbered > 0 {
        how.push_str("Put the number in front of your answer. Several at once is fine.\n");
    }
    if numbered < named.len() {
        how.push_str("Answer a line without a number in its chat.\n");
    }
    lines.push(format!("{how}List: {list_link}"));
    // A blank line between the questions, for a phone.
    lines.join("\n\n")
}

#[cfg(test)]
#[path = "needs_you_tests.rs"]
mod tests;
