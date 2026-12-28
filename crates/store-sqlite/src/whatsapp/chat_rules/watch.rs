//! Finds linked chats whose rules file Core cannot read. Each gets one inbox
//! alert per outage. Their WhatsApp messages wait; a chat only the owner reads
//! also says so. Once the file is readable, the messages are taken in order.
use super::{open_rules, ChatRules};
use crate::conversation_resources::now_ms;
use crate::{db, Store};
use orkestr_v2_application::{Result, StoreError};
use orkestr_v2_contracts::operator_alerts::{AlertEvent, Severity};
use orkestr_v2_contracts::{ConversationId, OwnerId};
use sqlx::{FromRow, SqliteConnection};
use std::collections::BTreeMap;

pub(crate) const ALERT_SOURCE: &str = "whatsapp:chat-rules";
const WAITING_POST: &str = "chat-rules-waiting:";
const WAITING_TEXT: &str = "I can't read this chat's rules right now. Your messages are saved and I'll answer them as soon as the rules are back.";

#[derive(FromRow)]
struct Linked {
    binding_id: String,
    owner_id: String,
    conversation_id: String,
    name: String,
    /// Every link of the conversation reaches the owner alone. A post in it can
    /// go out through any of them.
    owner_only: bool,
    /// The message at the front, if it waits for a retry: for the rules, or
    /// for a full queue once they are back.
    waiting: Option<String>,
}

async fn linked(tx: &mut SqliteConnection) -> Result<Vec<Linked>> {
    sqlx::query_as(
        "SELECT b.binding_id,b.owner_id,b.conversation_id,
                coalesce((SELECT name FROM conversation_directory d
                  WHERE d.owner_id=b.owner_id AND d.conversation_id=b.conversation_id),'') AS name,
                NOT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings l
                  WHERE l.owner_id=b.owner_id AND l.conversation_id=b.conversation_id
                    AND l.state<>'revoked'
                    AND (NOT EXISTS(SELECT 1 FROM whatsapp_egress_policies p
                           WHERE p.binding_id=l.binding_id AND p.binding_generation=l.grant_generation
                             AND p.owner_only_verified=1 AND p.has_listed_participants=0)
                         OR EXISTS(SELECT 1 FROM whatsapp_ingress_aliases m
                           WHERE m.binding_id=l.binding_id AND m.active=1 AND m.role='member')))
                AS owner_only,
                (SELECT CASE WHEN e.state='held'
                    AND substr(e.reason,1,instr(e.reason||':',':')-1) IN ('intake_held','queue_busy')
                    THEN e.event_id END
                  FROM whatsapp_ingress_events e
                  WHERE e.binding_id=b.binding_id AND e.sequence>b.settled_through
                  ORDER BY e.sequence LIMIT 1) AS waiting
         FROM whatsapp_ingress_bindings b JOIN whatsapp_sender_accounts a USING(account_id)
         WHERE b.state='enabled' AND a.owner_kind='core'",
    )
    .fetch_all(tx)
    .await
    .map_err(db)
}

impl ChatRules {
    /// The linked chats whose rules file cannot be opened, by binding.
    async fn unreadable(
        &self,
        tx: &mut SqliteConnection,
        chats: &[Linked],
    ) -> Result<BTreeMap<String, bool>> {
        let mut paths = Vec::new();
        for chat in chats {
            if let Some(path) = self
                .path_for_binding(tx, &chat.binding_id, &chat.owner_id, &chat.conversation_id)
                .await?
            {
                paths.push((chat.binding_id.clone(), path));
            }
        }
        tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .map(|(binding, path)| (binding, open_rules(&path).is_none()))
                .collect()
        })
        .await
        .map_err(db)
    }
}

impl Store {
    /// One pass over the chats linked to a Core-owned account.
    pub async fn watch_whatsapp_chat_rules(&self) -> Result<()> {
        // Most passes change nothing and need no writer.
        let mut connection = self.pool.acquire().await.map_err(db)?;
        let chats = linked(&mut connection).await?;
        let unreadable = self
            .whatsapp_chat_rules
            .unreadable(&mut connection, &chats)
            .await?;
        let firing: Vec<(String, String)> = sqlx::query_as(
            "SELECT owner_id,name FROM operator_alerts WHERE source=? AND state='firing'",
        )
        .bind(ALERT_SOURCE)
        .fetch_all(&mut *connection)
        .await
        .map_err(db)?;
        drop(connection);
        let missing = |binding: &str| unreadable.get(binding) == Some(&true);
        // One chat that fails does not stop the others.
        let mut failed = None;
        for chat in &chats {
            let known = firing.iter().any(|(_, name)| name == &chat.binding_id);
            if missing(&chat.binding_id) {
                if let Err(error) = self.report_unreadable(chat, known).await {
                    failed = Some(error);
                }
            } else if unreadable.contains_key(&chat.binding_id) && chat.waiting.is_some() {
                let owner = OwnerId(crate::parse(chat.owner_id.clone())?);
                if let Err(error) = self.drain_whatsapp_ingress(&owner, &chat.binding_id).await {
                    failed = Some(error);
                }
            }
        }
        // Readable again, or no longer linked.
        for (owner, name) in firing.iter().filter(|(_, name)| !missing(name)) {
            let mut tx = self.begin_writer().await.map_err(db)?;
            let title = "A chat's rules are no longer missing".to_owned();
            record(&mut tx, owner, name, Severity::Ok, title, None).await?;
            tx.commit().await.map_err(db)?;
        }
        failed.map_or(Ok(()), Err)
    }

    async fn report_unreadable(&self, chat: &Linked, known: bool) -> Result<()> {
        // The front message stays the same until the rules are back, so its ID
        // makes this one post per outage.
        let mut post = chat
            .waiting
            .as_ref()
            .filter(|_| chat.owner_only)
            .map(|event| {
                let key = crate::digest(&format!("{}/{event}", chat.binding_id));
                format!("{WAITING_POST}{key}")
            });
        if let Some(key) = &post {
            let told: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM conversation_posts
                 WHERE owner_id=? AND conversation_id=? AND request_key=?)",
            )
            .bind(&chat.owner_id)
            .bind(&chat.conversation_id)
            .bind(key)
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
            if told {
                post = None;
            }
        }
        if known && post.is_none() {
            return Ok(());
        }
        let mut tx = self.begin_writer().await.map_err(db)?;
        if !known {
            let short: String = chat.binding_id.chars().take(8).collect();
            eprintln!("ALERT whatsapp_chat_rules_unavailable binding={short}");
            let name: String = chat
                .name
                .chars()
                .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
                .take(50)
                .collect();
            let name = if name.trim().is_empty() { short } else { name };
            record(
                &mut tx,
                &chat.owner_id,
                &chat.binding_id,
                Severity::Warn,
                format!("Core cannot read the rules of the chat {name}"),
                Some("Its WhatsApp messages wait and are answered once the file can be read. Timers, app messages and posts run without the rules."),
            )
            .await?;
        }
        if let Some(key) = post {
            crate::conversation_posts::insert_core_alert_post(
                &mut tx,
                &chat.owner_id,
                &chat.conversation_id,
                &key,
                WAITING_TEXT,
                now_ms().max(1),
            )
            .await
            .map_err(|_| StoreError::Unavailable)?;
        }
        let conversation = ConversationId(crate::parse(chat.conversation_id.clone())?);
        self.commit_inbox(tx, &conversation).await.map_err(db)
    }
}

async fn record(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: &str,
    binding: &str,
    severity: Severity,
    title: String,
    what: Option<&str>,
) -> Result<()> {
    let now = now_ms();
    let event = AlertEvent {
        source: ALERT_SOURCE.into(),
        name: binding.into(),
        event_id: uuid::Uuid::new_v4().to_string(),
        severity,
        action_item: severity == Severity::Warn,
        case_id: None,
        title,
        what: what.map(str::to_owned),
        impact: None,
        action: what.map(|_| "Give Core read access to the chat's rules file.".into()),
        link: None,
        occurred_at: Some(now),
        first_seen: None,
        chat: None,
        name_only: false,
    };
    crate::operator_alerts::record_core_alert(tx, owner, &event, now)
        .await
        .map(drop)
}
