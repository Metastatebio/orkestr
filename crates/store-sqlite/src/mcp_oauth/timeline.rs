//! The visible timeline of one conversation, read a page at a time.
//!
//! It holds the selected archive in its own order, then the messages and the
//! accepted answers by event sequence, with the comments of assistants after
//! the last event that is not newer. Each part is read along an index from the
//! page's place on, so a page costs the same however long the history is.
use super::bridge_tools::{ToolResult, FAILED};
use crate::archived_history::MCP_VISIBLE_ARCHIVE;
use sqlx::{sqlite::SqliteRow, Row, SqliteConnection};

/// The most characters of one message a chat gets of another chat. A page of
/// 100 stays below the response limit, whatever JSON makes of the characters.
pub(super) const CHAT_TEXT_MAX: i64 = 20_000;
const NO_REPLY: &str = "'NO_REPLY'";

/// Whose timeline, and for whom.
pub(super) struct Timeline<'a> {
    pub owner: &'a str,
    pub conversation: &'a str,
    pub archive: Option<i64>,
    /// For another chat of the owner: without the results of host tools, and
    /// long messages shortened.
    pub for_chat: bool,
}

/// The place of an entry; the next page starts right behind it.
#[derive(Clone, Debug, PartialEq)]
enum Place {
    Archive(i64),
    Event { sequence: i64, ms: i64 },
    Comment { ms: i64, id: String },
}

#[derive(Debug)]
pub(super) struct Entry {
    place: Place,
    pub id: String,
    pub text: String,
    pub cut_characters: i64,
    pub stamp: String,
    pub assistant: bool,
    pub archived: bool,
    pub source: Option<String>,
    pub request_key: Option<String>,
    pub agent: Option<String>,
}

#[derive(Clone, Copy)]
enum Part {
    Archive,
    Messages,
    Answers,
    Comments,
}

/// Which entries of a part, always at most `?4` of them.
#[derive(Clone, Copy)]
enum Pick {
    /// The newest, newest first.
    Newest,
    /// Those behind `?3`, oldest first; a comment's place is `?3` and `?5`.
    After,
    /// Those in front of `?3`, newest first; a comment's place is `?3` and `?5`.
    Before,
    /// The one with the id `?3`.
    Id,
}

fn sql(part: Part, pick: Pick, for_chat: bool) -> String {
    let text = |value: &str| {
        if for_chat {
            format!(
                "substr({value},1,{CHAT_TEXT_MAX}) AS text,
                 max(length({value})-{CHAT_TEXT_MAX},0) AS cut"
            )
        } else {
            format!("{value} AS text, 0 AS cut")
        }
    };
    let by = |place: &str, id: &str| match pick {
        Pick::Newest => format!("1 ORDER BY {place} DESC LIMIT ?4"),
        Pick::After => format!("{place}>?3 ORDER BY {place} LIMIT ?4"),
        Pick::Before => format!("{place}<?3 ORDER BY {place} DESC LIMIT ?4"),
        Pick::Id => format!("{id}=?3 LIMIT ?4"),
    };
    match part {
        Part::Archive => format!(
            "SELECT a.source_message_id AS id, {}, coalesce(a.created_at,'') AS stamp, a.role,
                    a.source_kind AS source, NULL AS request_key, NULL AS agent, a.source_position AS position
               FROM archived_history_messages a
              WHERE a.source_row=?5 AND {MCP_VISIBLE_ARCHIVE} AND {}",
            text("a.text"),
            by("a.source_position", "a.source_message_id")
        ),
        Part::Messages => format!(
            "SELECT m.id, {}, e.occurred_at AS stamp, 'user' AS role, coalesce(a.author,'api') AS source,
                    m.request_key, NULL AS agent, e.sequence AS position
               FROM events e CROSS JOIN messages m ON m.id=e.message_id
               LEFT JOIN message_authors a ON a.message_id=m.id
               LEFT JOIN message_revisions v ON v.id=(SELECT edit.id FROM message_revisions edit
                     WHERE edit.target_message_id=m.id AND edit.part=0 ORDER BY edit.revision DESC LIMIT 1)
              WHERE e.conversation_id=?2 AND e.kind='message_accepted'
                AND m.owner_id=?1 AND m.conversation_id=?2 AND coalesce(v.kind,'')<>'delete'
                AND (m.request_key NOT GLOB 'mcp:*f' OR EXISTS(
                      SELECT 1 FROM reasoning_inbox i WHERE i.message_id=m.id))
                AND NOT EXISTS(SELECT 1 FROM message_retries retry WHERE retry.retry_of=m.id)
                {} AND {}",
            text("coalesce(v.text,m.text)"),
            // The fence is what makes a message the result of a host tool.
            if for_chat {
                "AND NOT EXISTS(SELECT 1 FROM source_admission_fences f WHERE f.message_id=m.id)"
            } else {
                ""
            },
            by("e.sequence", "e.message_id")
        ),
        Part::Answers => format!(
            "SELECT a.completion_event_id AS id, {}, e.occurred_at AS stamp, 'assistant' AS role, NULL AS source,
                    NULL AS request_key, NULL AS agent, e.sequence AS position
               FROM {}
               {evidence}
               CROSS JOIN production_payloads p ON p.id=(
                  SELECT payload.id FROM production_payloads payload
                  JOIN production_observations progress ON progress.event_id=payload.event_id
                  WHERE payload.run_id=r.id AND payload.owner_id=?1 AND payload.conversation_id=?2
                    AND progress.run_id=r.id AND progress.kind='progress' AND progress.run_sequence<o.run_sequence
                  ORDER BY progress.run_sequence DESC LIMIT 1)
              WHERE a.owner_id=?1 AND a.conversation_id=?2 AND e.conversation_id=?2 AND e.kind='execution_accepted'
                AND trim(p.text,char(32,9,10,13))<>{NO_REPLY} AND {}",
            text("p.text"),
            match pick {
                Pick::Id => "production_acceptances a CROSS JOIN events e ON e.id=a.event_id",
                _ => "events e CROSS JOIN production_acceptances a ON a.event_id=e.id",
            },
            by("e.sequence", "a.completion_event_id"),
            evidence = crate::production_runtime::ACCEPTED_RESULT_EVIDENCE,
        ),
        Part::Comments => format!(
            "SELECT c.message_id AS id, {}, strftime('%Y-%m-%dT%H:%M:%fZ',c.created_at_ms/1000.0,'unixepoch') AS stamp,
                    'assistant' AS role, NULL AS source, NULL AS request_key, c.agent_id AS agent,
                    c.created_at_ms AS position
               FROM mcp_bridge_comments c
              WHERE c.owner_id=?1 AND c.conversation_id=?2
                AND trim(c.text,char(32,9,10,13))<>{NO_REPLY} AND {}",
            text("c.text"),
            match pick {
                Pick::Newest => "1 ORDER BY c.created_at_ms DESC,c.message_id DESC LIMIT ?4",
                Pick::After => {
                    "(c.created_at_ms,c.message_id)>(?3,?5)
                     ORDER BY c.created_at_ms,c.message_id LIMIT ?4"
                }
                Pick::Before => {
                    "(c.created_at_ms,c.message_id)<(?3,?5)
                     ORDER BY c.created_at_ms DESC,c.message_id DESC LIMIT ?4"
                }
                Pick::Id => "c.message_id=?3 LIMIT ?4",
            }
        ),
    }
}

fn milliseconds(stamp: &str) -> ToolResult<i64> {
    stamp
        .parse::<jiff::Timestamp>()
        .map(|at| at.as_millisecond())
        .map_err(|_| FAILED)
}

fn entry(part: Part, row: SqliteRow) -> ToolResult<Entry> {
    let (id, stamp): (String, String) = (row.get("id"), row.get("stamp"));
    let position: i64 = row.get("position");
    let place = match part {
        Part::Archive => Place::Archive(position),
        Part::Messages | Part::Answers => Place::Event {
            sequence: position,
            ms: milliseconds(&stamp)?,
        },
        Part::Comments => Place::Comment {
            ms: position,
            id: id.clone(),
        },
    };
    Ok(Entry {
        place,
        id,
        stamp,
        text: row.get("text"),
        cut_characters: row.get("cut"),
        assistant: row.get::<&str, _>("role") == "assistant",
        archived: matches!(part, Part::Archive),
        source: row.get("source"),
        request_key: row.get("request_key"),
        agent: row.get("agent"),
    })
}

/// Events and comments, each oldest first, as one list: a comment stands
/// behind the events that are not newer.
fn merged(events: Vec<Entry>, comments: Vec<Entry>) -> Vec<Entry> {
    let ms = |entry: &Entry| match entry.place {
        Place::Archive(_) => i64::MIN,
        Place::Event { ms, .. } | Place::Comment { ms, .. } => ms,
    };
    let mut all = Vec::with_capacity(events.len() + comments.len());
    let mut comments = comments.into_iter().peekable();
    for event in events {
        while let Some(comment) = comments.next_if(|comment| ms(comment) < ms(&event)) {
            all.push(comment);
        }
        all.push(event);
    }
    all.extend(comments);
    all
}

impl Timeline<'_> {
    async fn part<T>(
        &self,
        conn: &mut SqliteConnection,
        part: Part,
        pick: Pick,
        from: T,
        limit: i64,
        id: &str,
    ) -> ToolResult<Vec<Entry>>
    where
        T: for<'q> sqlx::Encode<'q, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + 'static,
    {
        let query = sql(part, pick, self.for_chat);
        let query = sqlx::query(&query)
            .bind(self.owner.to_owned())
            .bind(self.conversation.to_owned())
            .bind(from)
            .bind(limit);
        let query = match (part, pick) {
            (Part::Archive, _) => query.bind(self.archive),
            (Part::Comments, Pick::After | Pick::Before) => query.bind(id.to_owned()),
            _ => query,
        };
        let rows = query.fetch_all(conn).await.map_err(|_| FAILED)?;
        let mut entries = rows
            .into_iter()
            .map(|row| entry(part, row))
            .collect::<ToolResult<Vec<_>>>()?;
        if matches!(pick, Pick::Newest | Pick::Before) {
            entries.reverse();
        }
        Ok(entries)
    }

    /// Messages and answers as one list, oldest first.
    async fn events(
        &self,
        conn: &mut SqliteConnection,
        pick: Pick,
        from: i64,
        limit: i64,
    ) -> ToolResult<Vec<Entry>> {
        let mut events = self
            .part(conn, Part::Messages, pick, from, limit, "")
            .await?;
        events.extend(
            self.part(conn, Part::Answers, pick, from, limit, "")
                .await?,
        );
        events.sort_by_key(|entry| match entry.place {
            Place::Event { sequence, .. } => sequence,
            _ => 0,
        });
        Ok(events)
    }

    /// The newest `limit` entries, oldest first.
    pub async fn newest(&self, conn: &mut SqliteConnection, limit: i64) -> ToolResult<Vec<Entry>> {
        let events = self.events(conn, Pick::Newest, 0, limit).await?;
        let comments = self
            .part(conn, Part::Comments, Pick::Newest, 0, limit, "")
            .await?;
        self.with_archive(conn, merged(events, comments), limit)
            .await
    }

    /// At most `limit` entries in front of the entry `id`, oldest first; none
    /// when the timeline has no such entry.
    pub async fn before(
        &self,
        conn: &mut SqliteConnection,
        id: &str,
        limit: i64,
    ) -> ToolResult<Option<Vec<Entry>>> {
        let Some(place) = self.find(conn, id).await? else {
            return Ok(None);
        };
        let (sequence, ms, comment) = match place {
            Place::Archive(position) => {
                let page = self.part(conn, Part::Archive, Pick::Before, position, limit, "");
                return page.await.map(Some);
            }
            // A comment of the event's own moment stands behind the event.
            Place::Event { sequence, ms } => (sequence, ms, String::new()),
            Place::Comment { ms, id } => (self.last_event(conn, ms).await? + 1, ms, id),
        };
        let events = self.events(conn, Pick::Before, sequence, limit).await?;
        let comments = self
            .part(conn, Part::Comments, Pick::Before, ms, limit, &comment)
            .await?;
        let page = self.with_archive(conn, merged(events, comments), limit);
        page.await.map(Some)
    }

    /// The last `limit` of `native`, with the end of the archive in front while
    /// there is room.
    async fn with_archive(
        &self,
        conn: &mut SqliteConnection,
        mut native: Vec<Entry>,
        limit: i64,
    ) -> ToolResult<Vec<Entry>> {
        native.drain(..native.len().saturating_sub(limit as usize));
        let left = limit - native.len() as i64;
        if left == 0 {
            return Ok(native);
        }
        let mut page = self
            .part(conn, Part::Archive, Pick::Newest, 0, left, "")
            .await?;
        page.extend(native);
        Ok(page)
    }

    /// At most `limit` entries behind the entry `id`, oldest first; none when
    /// the timeline has no such entry.
    pub async fn after(
        &self,
        conn: &mut SqliteConnection,
        id: &str,
        limit: i64,
    ) -> ToolResult<Option<Vec<Entry>>> {
        let Some(place) = self.find(conn, id).await? else {
            return Ok(None);
        };
        let mut page = Vec::new();
        let (sequence, ms, comment) = match place {
            Place::Archive(position) => {
                page = self
                    .part(conn, Part::Archive, Pick::After, position, limit, "")
                    .await?;
                (i64::MIN, i64::MIN, String::new())
            }
            // Every comment of this moment stands behind the event.
            Place::Event { sequence, ms } => (sequence, ms, String::new()),
            Place::Comment { ms, id } => (self.last_event(conn, ms).await?, ms, id),
        };
        if (page.len() as i64) < limit {
            let events = self.events(conn, Pick::After, sequence, limit).await?;
            let comments = self
                .part(conn, Part::Comments, Pick::After, ms, limit, &comment)
                .await?;
            page.extend(merged(events, comments));
            page.truncate(limit as usize);
        }
        Ok(Some(page))
    }

    async fn find(&self, conn: &mut SqliteConnection, id: &str) -> ToolResult<Option<Place>> {
        for part in [Part::Archive, Part::Messages, Part::Answers, Part::Comments] {
            let found = self
                .part(conn, part, Pick::Id, id.to_owned(), 1, "")
                .await?;
            if let Some(entry) = found.into_iter().next() {
                return Ok(Some(entry.place));
            }
        }
        Ok(None)
    }

    /// The sequence of the conversation's last event that is not newer than
    /// `ms`. No index holds the times, but they grow with the sequence.
    async fn last_event(&self, conn: &mut SqliteConnection, ms: i64) -> ToolResult<i64> {
        let newest: Option<i64> =
            sqlx::query_scalar("SELECT max(sequence) FROM events WHERE conversation_id=?")
                .bind(self.conversation)
                .fetch_one(&mut *conn)
                .await
                .map_err(|_| FAILED)?;
        let (mut below, mut above) = (-1, newest.unwrap_or(-1) + 1);
        while above - below > 1 {
            let middle = below + (above - below) / 2;
            let row: Option<(i64, String)> = sqlx::query_as(
                "SELECT sequence,occurred_at FROM events
                  WHERE conversation_id=? AND sequence<=? ORDER BY sequence DESC LIMIT 1",
            )
            .bind(self.conversation)
            .bind(middle)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|_| FAILED)?;
            match row {
                Some((_, stamp)) if milliseconds(&stamp)? > ms => above = middle,
                _ => below = middle,
            }
        }
        Ok(below)
    }
}

#[cfg(test)]
#[path = "timeline_tests.rs"]
mod tests;
