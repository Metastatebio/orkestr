use super::*;
use crate::capability_registry::governance::hex;
use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305, NONCE_LEN},
    rand::{SecureRandom, SystemRandom},
};
use std::fmt::Write;
use std::sync::OnceLock;

const CANDIDATE_BUDGET: i64 = 2_000;

pub(super) async fn inputs(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    request: &ReadRequest,
    since: i64,
) -> Result<Value> {
    let projection = format!(
        "SELECT e.sequence AS sequence,json_object('text',substr({CURRENT_TEXT},1,4096),
                    'accepted_at_ms',CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER)) AS body
         FROM candidates e
         CROSS JOIN messages m ON m.id=e.message_id AND m.owner_id=?1 AND m.conversation_id=?2
         CROSS JOIN message_authors a ON a.message_id=m.id
         {LATEST_REVISION}
         WHERE unixepoch(e.occurred_at,'subsec')>=?6/1000.0
           AND a.author IN ('owner','v1_owner') AND {HUMAN_INPUT}
           AND m.request_key NOT LIKE 'chat-fresh-session-%'"
    );
    event_page(tx, owner, chat, request, since, &projection).await
}

pub(super) async fn delivery_intakes(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    request: &ReadRequest,
    since: i64,
) -> Result<Value> {
    let visible: bool = sqlx::query_scalar(&format!(
        "{DIRECTORY} SELECT EXISTS(SELECT 1 FROM visible WHERE conversation_id=?2 AND archived=0)"
    ))
    .bind(owner)
    .bind(chat)
    .fetch_one(&mut *tx)
    .await
    .map_err(unavailable)?;
    if !visible {
        return Err(ResourceError::NotFound);
    }
    let projection = "SELECT e.sequence AS sequence,json_object(
             'message_id',e.message_id,'event_id',e.id,'sequence',e.sequence,'request_key',m.request_key,
             'runs',json((SELECT json_group_array(json_object(
                 'run_id',r.id,'role',r.role,'state',r.state,'lease_deadline_ms',r.lease_deadline_ms,
                 'progress_at',(SELECT max(e2.occurred_at) FROM production_observations o
                     JOIN events e2 ON e2.id=o.event_id
                     WHERE o.run_id=r.id AND o.kind='progress')))
                 FROM (SELECT id,role,state,lease_deadline_ms
                     FROM production_runs
                     WHERE owner_id=?1 AND conversation_id=?2 AND role IN ('deep','fast')
                       AND (event_id=e.id OR id=i.admitted_run_id)
                     ORDER BY scope_sequence DESC, rowid DESC LIMIT 32) r))) AS body
         FROM candidates e
         JOIN messages m ON m.id=e.message_id AND m.owner_id=?1 AND m.conversation_id=?2
         LEFT JOIN reasoning_inbox i ON i.conversation_id=?2 AND i.message_id=e.message_id
         WHERE m.actor_kind='owner' AND unixepoch(e.occurred_at,'subsec')>=?6/1000.0";
    event_page(tx, owner, chat, request, since, projection).await
}

pub(super) async fn event_page(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    request: &ReadRequest,
    since: i64,
    projection: &str,
) -> Result<Value> {
    let newest = request.query.newest == Some(true);
    let inputs = matches!(request.route, Route::Inputs | Route::DeliveryIntakes);
    let (comparison, order, reverse, default) = if newest {
        ("<", "DESC", "ASC", i64::MAX)
    } else {
        (">", "ASC", "DESC", 0)
    };
    let (index, kind) = if inputs {
        (
            "INDEXED BY capability_read_inputs",
            "AND kind='message_accepted'",
        )
    } else {
        ("", "")
    };
    let cursor = CursorScope::new(owner, chat, request)?;
    let bound = match request.query.resume.as_deref() {
        Some(resume) => cursor.open(resume)?,
        None => request.query.after.unwrap_or(default),
    };

    // Filter only within the bounded sequence range. Time can go backwards
    // within a chat, so an old timestamp alone cannot end the remaining seek.
    // The edge probe performs at most one extra index lookup for exhaustion.
    let sql = format!(
        "WITH candidates AS MATERIALIZED (
            SELECT id,sequence,owner_id,conversation_id,message_id,occurred_at,kind,schema_version
            FROM events {index} WHERE conversation_id=?2 AND sequence{comparison}?3 {kind}
            ORDER BY sequence {order} LIMIT ?4
         ), edge AS MATERIALIZED (
            SELECT sequence FROM candidates ORDER BY sequence {reverse} LIMIT 1
         ), items AS MATERIALIZED (
            {projection} ORDER BY sequence {order} LIMIT ?5
         )
         SELECT sequence,body FROM items
         UNION ALL
         SELECT edge.sequence,NULL FROM edge
         WHERE (SELECT count(*) FROM candidates)=?4 AND EXISTS(
             SELECT 1 FROM events {index} WHERE conversation_id=?2
                AND sequence{comparison}edge.sequence {kind}
         )
         ORDER BY 1 {order}"
    );
    let limit = request.limit();
    let query = sqlx::query_as(&sql)
        .bind(owner)
        .bind(chat)
        .bind(bound)
        .bind(CANDIDATE_BUDGET)
        .bind(limit + 1);
    let query = if inputs { query.bind(since) } else { query };
    let rows: Vec<(i64, Option<String>)> = query.fetch_all(tx).await.map_err(unavailable)?;
    let mut items = Vec::new();
    let mut edge = None;
    for (sequence, body) in rows {
        if let Some(body) = body {
            items.push((sequence, body));
        } else {
            edge = Some(sequence);
        }
    }

    let mut output = page(items, limit)?;
    // A normal page cursor takes priority. An unreturned match inside the
    // scanned range must be visible on the next page.
    let resume = edge.filter(|_| output["next_after"].is_null());
    output["incomplete"] = json!(resume.is_some());
    let resume = resume.map(|sequence| cursor.seal(sequence)).transpose()?;
    output["resume_cursor"] = json!(resume);
    Ok(output)
}

// The scan edge can be a filtered event. Encrypt only its sequence and
// authenticate the scope and original query options as associated data.
struct CursorScope(String);

impl CursorScope {
    fn new(owner: &str, chat: &str, request: &ReadRequest) -> Result<Self> {
        let q = &request.query;
        Ok(Self(crate::capability_registry::json(&(
            owner,
            chat,
            request.route.permission(),
            q.limit,
            q.since_ms,
            q.newest,
            q.human,
        ))?))
    }

    fn key() -> Result<&'static LessSafeKey> {
        static KEY: OnceLock<Option<LessSafeKey>> = OnceLock::new();
        KEY.get_or_init(|| {
            let mut secret = [0; 32];
            SystemRandom::new().fill(&mut secret).ok()?;
            UnboundKey::new(&CHACHA20_POLY1305, &secret)
                .ok()
                .map(LessSafeKey::new)
        })
        .as_ref()
        .ok_or(ResourceError::Unavailable)
    }

    fn seal(&self, sequence: i64) -> Result<String> {
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new().fill(&mut nonce).map_err(unavailable)?;
        let mut sealed = sequence.to_be_bytes().to_vec();
        Self::key()?
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(self.0.as_bytes()),
                &mut sealed,
            )
            .map_err(unavailable)?;
        let mut token = String::new();
        for byte in nonce.into_iter().chain(sealed) {
            write!(&mut token, "{byte:02x}").expect("writing to a String");
        }
        Ok(token)
    }

    fn open(&self, token: &str) -> Result<i64> {
        let mut token = hex::<{ NONCE_LEN + 8 + 16 }>(token)
            .filter(|_| !token.bytes().any(|byte| byte.is_ascii_uppercase()))
            .ok_or(ResourceError::NotFound)?;
        let (nonce, sealed) = token.split_at_mut(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| ResourceError::NotFound)?;
        let position = Self::key()?
            .open_in_place(nonce, Aad::from(self.0.as_bytes()), sealed)
            .map_err(|_| ResourceError::NotFound)?;
        Ok(i64::from_be_bytes(
            position.try_into().map_err(|_| ResourceError::NotFound)?,
        ))
    }
}
