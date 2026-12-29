//! One short overview of all goals per week, written by Core from its records.
use super::{read, *};
use crate::{ledger::task_center::visible, timers::zoned};
use jiff::civil;
use orkestr_v2_contracts::ledger::GoalPace;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// From Monday 08:00 to Tuesday 12:00. After that the overview is not sent to
/// WhatsApp any more, and one that is not written yet is skipped.
const WEEKLY_OVERVIEW_OPEN_MS: i64 = 28 * 60 * 60 * 1000;
/// Starts the request key of the post: `weekly-overview:<ISO week>:<deadline>`, and of
/// the daily list in `needs_you.rs`. Only Core writes such a key, one per week or day.
pub const WEEKLY_OVERVIEW_KEY: &str = "weekly-overview:";
/// Goals listed by name. With the other lines the overview has at most 12.
const NAMED: usize = 7;

/// The owner's one setting: which chat gets the overview and when.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeeklyOverview {
    pub conversation: ConversationId,
    pub timezone: String,
    /// 1 is Monday.
    pub weekday: u8,
    pub minute_of_day: u16,
}

impl WeeklyOverview {
    /// The post key of the overview that is due now, if any.
    fn due(&self, now: i64) -> Result<Option<String>> {
        let open = now - WEEKLY_OVERVIEW_OPEN_MS;
        let start = zoned::next(&self.timezone, Some(self.weekday), self.minute_of_day, open)
            .map_err(|_| ResourceError::Invalid)?;
        // The owner's week, whatever the zone of the setting.
        let day: civil::Date = read::owner_date(start).parse().map_err(unavailable)?;
        let (week, end) = (day.iso_week_date(), start + WEEKLY_OVERVIEW_OPEN_MS);
        Ok((start <= now).then(|| {
            format!(
                "{WEEKLY_OVERVIEW_KEY}{}-W{:02}:{end}",
                week.year(),
                week.week()
            )
        }))
    }
}

/// Key and text of the overview that is due and not written yet. Reads only.
pub(crate) async fn draft_weekly_overview(
    c: &mut Conn,
    owner: &OwnerId,
    setting: &WeeklyOverview,
    list_link: &str,
    now: i64,
) -> Result<Option<(String, String)>> {
    let Some(key) = setting.due(now)? else {
        return Ok(None);
    };
    let owner = owner.to_string();
    if written(c, &owner, &key).await? {
        return Ok(None);
    }
    let since = now - 7 * DAY_MS;
    let goals = sqlx::query_as(&visible(
        "SELECT g.state,v.name,g.id IN (SELECT e.goal_id FROM ledger_goal_events e
             WHERE e.owner_id=?1 AND e.occurred_ms>=?2 AND (e.goal_revision=1
               OR e.event IN ('goal.set','goal.approved','goal.retargeted'))) AS changed
         FROM ledger_goals g JOIN visible v ON v.conversation_id=g.conversation_id
         WHERE g.owner_id=?1 AND (json_extract(g.state,'$.done_ms')>=?2
           OR json_extract(g.state,'$.status') NOT IN ('paused','done'))
         ORDER BY json_extract(g.state,'$.due'),g.id",
    ))
    .bind(&owner)
    .bind(since)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    let needs_you = super::super::task_center::open_questions(c, &owner, now).await?;
    let text = compose(&goals, &read::owner_date(now), needs_you, list_link)?;
    Ok(Some((key, text)))
}

/// Write the overview, once a week for the owner; true when this call wrote
/// it. The post then goes the way of every other post: it waits while WhatsApp
/// is down and is sent once.
pub(crate) async fn write_weekly_overview(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: &OwnerId,
    chat: &ConversationId,
    (key, text): &(String, String),
    now: i64,
) -> Result<bool> {
    let (owner, chat) = (owner.to_string(), chat.to_string());
    if written(tx, &owner, key).await? {
        return Ok(false);
    }
    crate::conversation_posts::insert_core_alert_post(tx, &owner, &chat, key, text, now)
        .await?
        .then_some(true)
        .ok_or(ResourceError::NotFound)
}

pub(super) async fn written(c: &mut Conn, owner: &str, key: &str) -> Result<bool> {
    let week = key.rsplit_once(':').map_or(key, |(week, _)| week);
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM conversation_posts WHERE owner_id=? AND request_key GLOB ?)",
    )
    .bind(owner)
    .bind(format!("{week}:*"))
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// One line of at most `max` characters.
pub(super) fn short(text: &str, max: usize) -> String {
    let clean = text.replace(char::is_control, " ");
    let line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// `goals` are the stored state, the chat and whether it changed this week.
fn compose(
    goals: &[(String, String, bool)],
    today: &str,
    needs_you: u64,
    list_link: &str,
) -> Result<String> {
    let (mut late, mut named, mut counts) = (Vec::new(), Vec::new(), [0; 4]);
    for (state, chat, changed) in goals {
        let goal: GoalState = serde_json::from_str(state).map_err(unavailable)?;
        let Some(pace) = goal.pace(today) else {
            continue;
        };
        counts[pace as usize] += 1;
        let mut line = format!("{} ({})", short(&goal.title, 80), short(chat, 80));
        if let Some(due) = &goal.due {
            let day = due.rsplit('-').collect::<Vec<_>>().join(".");
            line.push_str(&format!(", by {day}"));
        }
        if pace == GoalPace::Late {
            late.push(format!("Late: {line}"));
        } else if *changed && pace != GoalPace::Done {
            named.push(format!("New or changed: {line}"));
        }
    }
    // In the order of GoalPace, shown from the last to the first.
    let labels = ["without a date", "on time", "late", "reached this week"];
    let counted = counts.iter().zip(labels).rev().filter(|(n, _)| **n != 0);
    let counted: Vec<_> = counted.map(|(n, label)| format!("{n} {label}")).collect();
    let mut lines = vec!["*Goals this week*".to_owned()];
    lines.push(match counted.as_slice() {
        [] => "No active goals.".into(),
        counted => counted.join(" · "),
    });
    late.append(&mut named);
    let more = late.len().saturating_sub(NAMED);
    lines.extend(late.into_iter().take(NAMED));
    if more != 0 {
        lines.push(format!("+{more} more"));
    }
    lines.push(match needs_you {
        0 => "Nothing needs you.".into(),
        1 => "1 question needs you.".into(),
        n => format!("{n} questions need you."),
    });
    lines.push(format!("List: {list_link}"));
    let text = lines.join("\n");
    orkestr_v2_contracts::valid_post_text(&text)
        .then_some(text)
        .ok_or(ResourceError::Invalid)
}

#[cfg(test)]
#[path = "weekly_tests.rs"]
mod tests;
