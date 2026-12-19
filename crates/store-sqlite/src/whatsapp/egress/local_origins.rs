use super::*;
use orkestr_v2_application::StoreError;
use orkestr_v2_contracts::{
    ConversationId, LocalMessageOrigin, LocalRequestSpans, MessageId, OwnerId,
};

/// A local input's retained origin and admission evidence for the group copy.
#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub struct LocalInput {
    pub message_id: String,
    pub event_id: String,
    pub sequence: i64,
    pub admitted_ms: i64,
    pub text: String,
    pub role: String,
    pub label: String,
    pub source: String,
    pub group_mirror: bool,
    pub connected_assistant_label: Option<String>,
}

#[derive(sqlx::FromRow)]
struct LocalInputRow {
    #[sqlx(flatten)]
    input: LocalInput,
    request_spans: Option<String>,
}

pub(crate) async fn record_local_origin(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
    message: &MessageId,
    origin: &LocalMessageOrigin,
) -> std::result::Result<(), StoreError> {
    let request_spans = origin
        .request_spans
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| StoreError::Invalid)?;
    let count = sqlx::query(
        "INSERT INTO message_local_origins
         (message_id,binding_id,label,source,sender_ref,request_spans,group_mirror,connected_assistant_label)
         SELECT s.message_id,p.binding_id,?1,?2,?3,?8,
                ?4 AND coalesce(p.local_reply_mirror,0),
                CASE WHEN a.author='v1_agent' AND ?2='thread_bridge_message'
                     THEN p.connected_assistant_label END
         FROM message_request_sources s JOIN message_authors a USING(message_id)
         LEFT JOIN whatsapp_egress_policies p ON p.owner_id=s.owner_id AND p.conversation_id=?6
            AND EXISTS(SELECT 1 FROM whatsapp_egress_bindings b
                       JOIN whatsapp_ingress_bindings i USING(binding_id)
                       WHERE b.binding_id=p.binding_id AND b.generation=p.binding_generation
                         AND i.grant_generation=b.generation AND i.state='enabled' AND b.enabled=1)
         WHERE s.session_kind='service_browser' AND s.service_credential_id IS NOT NULL
           AND s.owner_id=?5 AND s.message_id=?7",
    )
    .bind(&origin.label)
    .bind(&origin.source)
    .bind(&origin.sender_ref)
    .bind(origin.group_reply)
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .bind(message.to_string())
    .bind(request_spans)
    .execute(tx)
    .await
    .map_err(|_| StoreError::Unavailable)?
    .rows_affected();
    if count != 1 {
        return Err(StoreError::Invalid);
    }
    Ok(())
}

impl Store {
    pub async fn whatsapp_local_inputs(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        binding_id: &str,
        after: i64,
        limit: u16,
    ) -> Result<Vec<LocalInput>> {
        if after < 0 || !(1..=MAX_LEDGER_PAGE).contains(&limit) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let rows: Vec<LocalInputRow> = sqlx::query_as(
            "SELECT m.id AS message_id,e.id AS event_id,m.sequence,m.text,o.request_spans,a.author AS role,
                    o.label,o.source,o.group_mirror,o.connected_assistant_label,
                    CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS admitted_ms
             FROM messages m JOIN message_authors a ON a.message_id=m.id
             JOIN message_local_origins o ON o.message_id=m.id
             JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
             WHERE (m.owner_id,m.conversation_id)=(?,?) AND m.sequence>? AND o.binding_id=? AND o.group_mirror=1
             ORDER BY m.sequence LIMIT ?",
        )
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .bind(after)
        .bind(binding_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(
                |LocalInputRow {
                     mut input,
                     request_spans,
                 }| {
                    input.text = match request_spans {
                        Some(spans) => serde_json::from_str::<LocalRequestSpans>(&spans)
                            .map_err(|error| db(sqlx::Error::Decode(Box::new(error))))?
                            .slices(&input.text)
                            .ok_or(RuntimeStoreError::InvalidInput)?
                            .concat(),
                        None => String::new(),
                    };
                    Ok(input)
                },
            )
            .collect()
    }
}
