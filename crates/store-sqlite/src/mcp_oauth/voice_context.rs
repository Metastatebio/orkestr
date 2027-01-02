//! What the voice assistant is told: a few KB of the owner's reachable chats,
//! without anything that looks like a password or a secret.
use super::{
    bridge_tools::{history_on, summaries_on, HistoryPage, ToolResult, FAILED},
    voice::{earlier, reachable, still, voice_on, VoiceKey},
    BridgeConversation,
};
use crate::{ledger::task_whatsapp::wait_text::redact_credentials, Store};
use orkestr_v2_contracts::ledger::GoalState;
use serde_json::{json, Value};
use sqlx::SqliteConnection;

/// Bytes of the goals, of the chat names and of one chat's messages.
const PART: usize = 3000;
/// A line that says one of these, and the line after it, is left out.
const SECRET_WORDS: [&str; 20] = [
    "passw",
    "kennwort",
    "şifre",
    "sifre",
    "parola",
    "passcode",
    "passphrase",
    "secret",
    "token",
    "api key",
    "api-key",
    "api_key",
    "apikey",
    "credential",
    "zugangsdaten",
    " 2fa",
    " otp",
    "one-time",
    "einmalcode",
    "doğrulama kodu",
];

/// `text` on one line without secrets, at most `most` characters.
pub(super) fn clean(text: &str, most: usize) -> String {
    let mut kept = Vec::new();
    let mut after = false;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let small = format!(" {}", line.to_lowercase());
        let secret = SECRET_WORDS.iter().any(|word| small.contains(word));
        kept.push(if secret || after { "[left out]" } else { line });
        after = secret;
    }
    kept.dedup();
    let line = redact_credentials(&kept.join(" "));
    match line.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// `text` on one line, unless something in it looks like a password or secret.
pub(super) fn safe(text: &str) -> Option<String> {
    let text = clean(text, usize::MAX);
    (!text.contains("[left out]") && !text.contains("[redacted]")).then_some(text)
}

/// The items that fit into [`PART`], in their order.
fn fitting(items: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let mut left = PART;
    items
        .into_iter()
        .take_while(|item| {
            let size = item.to_string().len() + 1;
            let fits = size <= left;
            left = left.saturating_sub(size);
            fits
        })
        .collect()
}

/// What the chats work on and what blocks it, blocked goals first. The one
/// place for a better list of what needs the owner (ORK-1082).
async fn board(
    conn: &mut SqliteConnection,
    owner: &str,
    chats: &[BridgeConversation],
) -> ToolResult<Vec<Value>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT conversation_id,state FROM ledger_goals WHERE owner_id=? ORDER BY rowid DESC",
    )
    .bind(owner)
    .fetch_all(conn)
    .await
    .map_err(|_| FAILED)?;
    let mut goals: Vec<(bool, Value)> = rows
        .iter()
        .filter_map(|(id, state)| {
            let chat = chats.iter().find(|chat| chat.conversation_id == *id)?;
            let goal: GoalState = serde_json::from_str(state).ok()?;
            if !goal.status.is_open() {
                return None;
            }
            let blocked: Vec<_> = goal.blockers.iter().map(|b| clean(b.text(), 160)).collect();
            Some((
                blocked.is_empty(),
                json!({"chat":clean(&chat.name, 80),"goal":clean(&goal.title, 120),
                    "progress":goal.progress.as_deref().map(|text| clean(text, 160)),"blocked_by":blocked}),
            ))
        })
        .collect();
    goals.sort_by_key(|(free, _)| *free);
    Ok(fitting(goals.into_iter().map(|(_, goal)| goal)))
}

/// The chats, last used first.
async fn latest_first(
    conn: &mut SqliteConnection,
    owner: &str,
) -> ToolResult<Vec<BridgeConversation>> {
    let chats = reachable(conn, owner).await?;
    let used = summaries_on(conn, owner, chats.clone()).await?;
    let mut chats: Vec<_> = used.into_iter().zip(chats).collect();
    chats.sort_by(|(a, _), (b, _)| b.updated_at.cmp(&a.updated_at));
    Ok(chats.into_iter().map(|(_, chat)| chat).collect())
}

/// The names of the chats with their ids, and which of them work now.
async fn names(
    conn: &mut SqliteConnection,
    owner: &str,
    chats: &[BridgeConversation],
) -> ToolResult<Vec<Value>> {
    let running: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT conversation_id FROM production_runs
          WHERE owner_id=? AND state IN ('starting','running')",
    )
    .bind(owner)
    .fetch_all(conn)
    .await
    .map_err(|_| FAILED)?;
    Ok(fitting(chats.iter().enumerate().map(|(at, chat)| {
        let mut item = json!({"id":format!("c{at}"),"name":clean(&chat.name, 80)});
        if running.contains(&chat.conversation_id) {
            item["working_now"] = true.into();
        }
        item
    })))
}

async fn context(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
    question: &str,
) -> ToolResult<(Value, Vec<BridgeConversation>)> {
    let owner = &voice.grant.owner_id;
    let mut chats = latest_first(conn, owner).await?;
    let earlier: Vec<_> = earlier(conn, voice, question)
        .await?
        .iter()
        .map(|(answer, text)| {
            let who = if *answer { "you" } else { "owner" };
            json!({who:clean(text, 400)})
        })
        .collect();
    let goals = board(conn, owner, &chats).await?;
    let names = names(conn, owner, &chats).await?;
    // Only what the model was told can be named.
    chats.truncate(names.len());
    Ok((
        json!({"earlier":earlier,"goals":goals,"chats":names}),
        chats,
    ))
}

impl Store {
    /// What is known before the first round of `question`, and the chats it
    /// names by their place: "c0" is the first.
    pub async fn mcp_voice_context(
        &self,
        key: &str,
        resource: &str,
        question: &str,
        now_ms: i64,
    ) -> ToolResult<(Value, Vec<BridgeConversation>)> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        context(&mut tx, &voice, question).await
    }

    /// The last messages of a chat the model was told of.
    pub async fn mcp_voice_read(
        &self,
        key: &str,
        resource: &str,
        chat: &BridgeConversation,
        now_ms: i64,
    ) -> ToolResult<Value> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        still(&mut tx, &voice, chat).await?;
        let history = history_on(
            &mut tx,
            &voice.grant.owner_id,
            chat,
            HistoryPage::Newest,
            8,
            true,
        )
        .await?;
        let newest = history.messages.iter().rev().map(
            |message| json!({"role":message.role,"at":message.created_at,"text":clean(&message.text, 700)}),
        );
        let mut messages = fitting(newest);
        messages.reverse();
        Ok(json!({"chat":clean(&chat.name, 80),"messages":messages}))
    }
}

#[test]
fn passwords_and_secrets_are_left_out_of_what_is_told() {
    let text = "Hello\nDas Passwort ist:\nhunter2\nYeni şifre: abc\n\nx\nBye Bearer abcdef";
    assert_eq!(clean(text, 200), "Hello [left out] Bye Bearer [redacted]");
    assert_eq!(clean("abcdef", 3), "abc…");
    assert_eq!(safe("My OTP is 1234").or(safe("a\nnew parola")), None);
    assert_eq!(safe(&format!("{}\nMy PIN\nparola", "x".repeat(5000))), None);
    assert_eq!(safe(" Our\nfootprint ").unwrap(), "Our footprint");
    let items = std::iter::repeat_with(|| json!("x".repeat(998))).take(5);
    assert_eq!(fitting(items).len(), 2);
}
