use super::*;

/// A Core custody object staged and verified before enqueue.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FileCustody {
    pub source_reference_id: String,
    pub object_key: String,
    pub content_ref: String,
    pub byte_length: i64,
    pub sha256: String,
}

impl FileCustody {
    /// The digest of the stored file in `object_key` (`<conversation>/<sha256>…`)
    /// when an archive of it is sent; `None` when the file itself is sent.
    pub fn archived_sha256(&self) -> Option<&str> {
        let stored = self.object_key.split_once('/')?.1.get(..64)?;
        (stored != self.sha256).then_some(stored)
    }

    /// The stored file's name, given the name it is sent under.
    pub fn source_name<'a>(&self, sent: &'a str) -> &'a str {
        match self.archived_sha256() {
            Some(_) => sent.strip_suffix(".zip").unwrap_or(sent),
            None => sent,
        }
    }
}

/// Request key prefix of the post that names a file with an unconfirmed send.
pub(super) const FILE_UNCONFIRMED_POST: &str = "file-unconfirmed:";

/// The line for a file that may or may not have reached WhatsApp.
pub(super) fn file_unconfirmed_line(name: &str) -> String {
    format!("May not have arrived on WhatsApp: {name}. It is in the Orkestr app.")
}

/// Request key prefix of the post that names a file the sender refused.
pub(super) const FILE_NOT_SENT_POST: &str = "file-not-sent:";

/// The line for a file that did not reach WhatsApp.
pub(super) fn file_not_sent_line(name: &str) -> String {
    format!("Not sent on WhatsApp: {name} (could not be sent). It is in the Orkestr app.")
}

/// The original file name of a row with a send's `action_json` and file columns.
pub(super) fn source_file_name(row: &SqliteRow) -> Result<String> {
    let action: serde_json::Value =
        serde_json::from_str(row.get("action_json")).map_err(|_| RuntimeStoreError::Conflict)?;
    let sent = action["attachment"]["filename"]
        .as_str()
        .ok_or(RuntimeStoreError::Conflict)?;
    Ok(custody(row).source_name(sent).to_owned())
}

pub(super) fn custody(row: &SqliteRow) -> FileCustody {
    FileCustody {
        source_reference_id: row.get("source_reference_id"),
        object_key: row.get("object_key"),
        content_ref: row.get("content_ref"),
        byte_length: row.get("byte_length"),
        sha256: row.get("sha256"),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplyPart {
    pub action_json: String,
    pub file: Option<FileCustody>,
}

impl Store {
    /// Queue the exact output once. The effect ID comes from the producer's
    /// durable output event and remains stable through continuation.
    pub async fn queue_whatsapp_reply(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        input: Uuid,
        route: &SendScope,
        effect: &str,
        parts: &[ReplyPart],
    ) -> Result<Vec<String>> {
        let mut tx = self.begin_writer().await?;
        unmanaged(&mut tx, route).await?;
        let ids = self
            .queue_whatsapp_reply_in(&mut tx, credential, producer, route, (input, effect), parts)
            .await?;
        tx.commit().await.map_err(db)?;
        Ok(ids)
    }

    /// Commit all groups of an observer output and record its exact part count.
    /// An older first group can be adopted by replaying the same parts.
    /// `closing`: the input this notice closes, retired in the same commit.
    pub async fn queue_whatsapp_reply_groups(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        route: &SendScope,
        groups: &[super::plan::ExportGroup],
        closing: Option<&orkestr_v2_contracts::MessageId>,
    ) -> Result<Vec<String>> {
        let first = groups.first().ok_or(RuntimeStoreError::InvalidInput)?;
        let total: usize = groups.iter().map(|group| group.parts.len()).sum();
        let mut tx = self.begin_writer().await?;
        unmanaged(&mut tx, route).await?;
        if let Some(message) = closing {
            super::plan::close(&mut tx, producer, message).await?;
        }
        let mut ids = Vec::with_capacity(total);
        for group in groups {
            ids.extend(
                self.queue_whatsapp_reply_in(
                    &mut tx,
                    credential,
                    producer,
                    route,
                    (group.input, &group.effect_id),
                    &group.parts,
                )
                .await?,
            );
        }
        let written = sqlx::query(
            "UPDATE automatic_reply_inputs
             SET provenance_json=json_set(provenance_json,'$.whatsapp_output_parts',?1)
             WHERE id=?2 AND (json_extract(provenance_json,'$.whatsapp_output_parts') IS NULL OR
                              json_extract(provenance_json,'$.whatsapp_output_parts')=?1)",
        )
        .bind(total as i64)
        .bind(first.input.to_string())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if written.rows_affected() != 1 {
            return Err(RuntimeStoreError::Conflict);
        }
        tx.commit().await.map_err(db)?;
        Ok(ids)
    }

    pub(super) async fn queue_whatsapp_reply_in(
        &self,
        tx: &mut SqliteConnection,
        credential: &str,
        producer: &AutomaticReplyProducer,
        route: &SendScope,
        identity: (Uuid, &str),
        parts: &[ReplyPart],
    ) -> Result<Vec<String>> {
        validate(parts)?;
        let (input, effect) = identity;
        if !valid_id(effect) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let (owner, conversation, revision) = self
            .whatsapp_reply_authority_in(tx, credential, producer, input)
            .await?;
        if producer.account_scope() != route.account_id {
            return Err(RuntimeStoreError::Fenced);
        }
        let binding = core_binding(tx, route, &owner, &conversation).await?;
        let generation: i64 = binding.get("generation");
        let from: i64 = binding.get("last_send_sequence");
        let prior = sqlx::query(
            "SELECT s.*, f.source_reference_id, f.object_key, f.content_ref, f.byte_length, f.sha256 FROM whatsapp_sends s
             LEFT JOIN whatsapp_send_files f USING(send_id)
             WHERE s.automatic_reply_input_id=? OR
                   (s.owner_id=? AND s.conversation_id=? AND s.source_effect_id=?)
             ORDER BY s.part_index",
        )
        .bind(input.to_string())
        .bind(&owner)
        .bind(&conversation)
        .bind(effect)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        if !prior.is_empty() {
            if prior.len() != parts.len() {
                return Err(RuntimeStoreError::Conflict);
            }
            return prior
                .iter()
                .zip(parts)
                .map(|(row, part)| {
                    let prior_file = row.get::<Option<String>, _>("source_reference_id").map(
                        |source_reference_id| FileCustody {
                            source_reference_id,
                            object_key: row.get("object_key"),
                            content_ref: row.get("content_ref"),
                            byte_length: row.get("byte_length"),
                            sha256: row.get("sha256"),
                        },
                    );
                    if row.get::<&str, _>("source_effect_id") != effect
                        || row.get::<i64, _>("binding_generation") != generation
                        || row.get::<i64, _>("permission_revision") != revision
                        || row.get::<&str, _>("action_json") != part.action_json
                        || scope(row) != *route
                        || prior_file != part.file
                    {
                        return Err(RuntimeStoreError::Conflict);
                    }
                    Ok(row.get("send_id"))
                })
                .collect();
        }
        let legacy: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM automatic_reply_sends WHERE input_id=?)",
        )
        .bind(input.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if legacy {
            return Err(RuntimeStoreError::Fenced);
        }

        let through = from
            .checked_add(parts.len() as i64)
            .ok_or(RuntimeStoreError::Conflict)?;
        let mut ids = Vec::with_capacity(parts.len());
        let input = input.to_string();
        for (index, part) in parts.iter().enumerate() {
            let json = &part.action_json;
            let id = Uuid::new_v4().simple().to_string();
            sqlx::query(
                "INSERT INTO whatsapp_sends(send_id,binding_id,binding_generation,permission_revision,
                   automatic_reply_input_id,owner_id,conversation_id,account_id,chat_id,chat_kind,
                   source_effect_id,part_index,sequence,action_json,action_sha256,state,created_ms,updated_ms)
                 VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,'queued',unixepoch()*1000,unixepoch()*1000)",
            )
            .bind(&id).bind(route.binding_id.as_str()).bind(generation).bind(revision)
            .bind(&input).bind(&owner).bind(&conversation).bind(&route.account_id)
            .bind(route.chat_id.as_str()).bind(&route.chat_kind).bind(effect)
            .bind(index as i64).bind(from + index as i64 + 1).bind(json)
            .bind(crate::digest(json)).execute(&mut *tx).await.map_err(db)?;
            if let Some(file) = &part.file {
                let inserted = sqlx::query(
                    "INSERT INTO whatsapp_send_files(send_id,source_reference_id,content_ref,object_key,byte_length,sha256)
                     SELECT ?,o.reference_id,?,?,?,? FROM attachment_objects o
                     JOIN attachment_manifests m ON m.id=o.manifest_id
                     WHERE o.reference_id=? AND o.removed=0 AND m.owner_id=? AND m.conversation_id=?",
                )
                .bind(&id).bind(&file.content_ref).bind(&file.object_key)
                .bind(file.byte_length).bind(&file.sha256)
                .bind(&file.source_reference_id).bind(&owner).bind(&conversation)
                .execute(&mut *tx).await.map_err(db)?.rows_affected();
                if inserted != 1 {
                    return Err(RuntimeStoreError::Fenced);
                }
            }
            ids.push(id);
        }
        sqlx::query("UPDATE whatsapp_egress_bindings SET last_send_sequence=? WHERE binding_id=?")
            .bind(through)
            .bind(route.binding_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        Ok(ids)
    }
}

impl Store {
    /// Mark a captured command started under the same ownership fence as its reply.
    pub async fn register_whatsapp_command_start(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        route: &SendScope,
        namespace: Uuid,
        identity: &str,
    ) -> Result<()> {
        let mut tx = self.begin_writer().await?;
        if producer.account_scope() != route.account_id {
            return Err(RuntimeStoreError::Fenced);
        }
        let (owner, conversation) = producer.owner_conversation();
        core_binding(&mut tx, route, &owner, &conversation).await?;
        self.whatsapp_route_producer_in(&mut tx, credential, producer)
            .await?;
        self.register_automatic_reply_input_in(&mut tx, credential, producer, namespace, identity)
            .await?;
        tx.commit().await.map_err(db)
    }

    /// Whether Core currently sends for `route`: the same binding, sender and
    /// route checks as a queued reply, without registering anything. A
    /// producer that may emit nothing (a silent output) checks this before it
    /// takes a source row away from the adapter. It reads in one read
    /// transaction and never takes the write lock; every enqueue checks the
    /// same fences again under the writer.
    pub async fn whatsapp_core_route(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        route: &SendScope,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        self.whatsapp_route_producer_in(&mut tx, credential, producer)
            .await?;
        if producer.account_scope() != route.account_id.as_str() {
            return Err(RuntimeStoreError::Fenced);
        }
        let (owner, conversation) = producer.owner_conversation();
        core_binding(&mut tx, route, &owner, &conversation).await?;
        // A read transaction ends with a commit: nothing was written.
        tx.commit().await.map_err(db)?;
        Ok(())
    }

    /// Why [`Self::whatsapp_core_route`] refuses `route`: the first failing
    /// check as a closed code, or `None` when Core sends for it now. It reads
    /// in its own transaction after the refusal, so a route that changed in
    /// between reads as `None`. It backs an alert and decides nothing.
    pub async fn whatsapp_core_route_refusal(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        route: &SendScope,
    ) -> Result<Option<&'static str>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        if let Some(reason) = self
            .whatsapp_route_producer_refusal_in(&mut tx, credential, producer)
            .await?
        {
            return Ok(Some(reason));
        }
        if producer.account_scope() != route.account_id.as_str() {
            return Ok(Some("account_scope"));
        }
        let (owner, conversation) = producer.owner_conversation();
        core_binding_refusal(&mut tx, route, &owner, &conversation).await
    }

    /// The send scope, owner and conversation of one egress binding.
    pub async fn whatsapp_egress_route_scope(
        &self,
        binding_id: &str,
    ) -> Result<Option<(SendScope, String, String)>> {
        let row = sqlx::query(
            "SELECT binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id
             FROM whatsapp_egress_bindings WHERE binding_id=?",
        )
        .bind(binding_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.map(|row| (scope(&row), row.get("owner_id"), row.get("conversation_id"))))
    }
}

/// A binding is managed once it has a policy, or while its account has any
/// open export cut: the plain reply path then sends nothing unplanned.
async fn unmanaged(tx: &mut SqliteConnection, route: &SendScope) -> Result<()> {
    let managed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_egress_policies WHERE binding_id=?)
             OR EXISTS(SELECT 1 FROM whatsapp_export_cuts c
                 WHERE c.account_id=?
                   AND NOT EXISTS(
                     SELECT 1 FROM whatsapp_reversal_inventories r
                     WHERE r.account_id=c.account_id AND r.cut_generation=c.cut_generation))",
    )
    .bind(&route.binding_id)
    .bind(&route.account_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if managed {
        return Err(RuntimeStoreError::Fenced);
    }
    Ok(())
}

async fn core_binding(
    tx: &mut SqliteConnection,
    route: &SendScope,
    owner: &str,
    conversation: &str,
) -> Result<SqliteRow> {
    let binding = sqlx::query(
        "SELECT b.* FROM whatsapp_egress_bindings b
         JOIN whatsapp_sender_accounts a USING(account_id)
         JOIN whatsapp_ingress_bindings i USING(binding_id)
         WHERE b.binding_id=? AND b.owner_id=? AND b.conversation_id=? AND b.enabled=1
           AND a.owner_kind='core' AND i.state='enabled' AND i.grant_generation=b.generation
           AND (b.owner_id,b.conversation_id,b.account_id,b.chat_id,b.chat_kind)
               =(i.owner_id,i.conversation_id,i.account_id,i.chat_id,i.chat_kind)",
    )
    .bind(route.binding_id.as_str())
    .bind(owner)
    .bind(conversation)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or(RuntimeStoreError::Fenced)?;
    if scope(&binding) != *route {
        return Err(RuntimeStoreError::Fenced);
    }
    Ok(binding)
}

/// The first [`core_binding`] check `route` fails, as a closed code.
async fn core_binding_refusal(
    tx: &mut SqliteConnection,
    route: &SendScope,
    owner: &str,
    conversation: &str,
) -> Result<Option<&'static str>> {
    let Some(egress) = sqlx::query("SELECT * FROM whatsapp_egress_bindings WHERE binding_id=?")
        .bind(route.binding_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
    else {
        return Ok(Some("egress_binding_missing"));
    };
    if egress.get::<String, _>("owner_id") != owner
        || egress.get::<String, _>("conversation_id") != conversation
    {
        return Ok(Some("egress_binding_conversation"));
    }
    if egress.get::<i64, _>("enabled") != 1 {
        return Ok(Some("egress_binding_disabled"));
    }
    let owner_kind: Option<String> =
        sqlx::query_scalar("SELECT owner_kind FROM whatsapp_sender_accounts WHERE account_id=?")
            .bind(egress.get::<String, _>("account_id"))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    match owner_kind.as_deref() {
        None => return Ok(Some("sender_account_missing")),
        Some("core") => {}
        Some(_) => return Ok(Some("sender_not_core")),
    }
    let Some(ingress) = sqlx::query("SELECT * FROM whatsapp_ingress_bindings WHERE binding_id=?")
        .bind(route.binding_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
    else {
        return Ok(Some("ingress_binding_missing"));
    };
    if ingress.get::<String, _>("state") != "enabled" {
        return Ok(Some("ingress_binding_not_enabled"));
    }
    if ingress.get::<i64, _>("grant_generation") != egress.get::<i64, _>("generation") {
        return Ok(Some("grant_generation"));
    }
    for column in [
        "owner_id",
        "conversation_id",
        "account_id",
        "chat_id",
        "chat_kind",
    ] {
        if ingress.get::<String, _>(column) != egress.get::<String, _>(column) {
            return Ok(Some("ingress_egress_mismatch"));
        }
    }
    if scope(&egress) != *route {
        return Ok(Some("scope_mismatch"));
    }
    Ok(None)
}

fn validate(parts: &[ReplyPart]) -> Result<()> {
    if parts.is_empty() || parts.len() > MAX_FILES + 1 {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let mut files = 0;
    let mut total = 0;
    for part in parts {
        // Leave room for the wire envelope and maximum-length scope identifiers.
        if part.action_json.len() > MAX_FRAME - 4096 {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let action: serde_json::Value =
            serde_json::from_str(&part.action_json).map_err(|_| RuntimeStoreError::InvalidInput)?;
        if action["type"] != "message" || !action["text"].is_string() {
            return Err(RuntimeStoreError::InvalidInput);
        }
        match &part.file {
            Some(file) => {
                let attachment = &action["attachment"];
                let size_bytes = file.byte_length.to_string();
                if !valid_id(&file.object_key)
                    || !valid_id(&file.content_ref)
                    || !(1..=MAX_FILE_BYTES).contains(&file.byte_length)
                    || attachment["size_bytes"] != size_bytes.as_str()
                    || attachment["sha256"] != file.sha256
                    || attachment["content_ref"] != file.content_ref
                    || attachment["attachment_id"] != file.source_reference_id
                {
                    return Err(RuntimeStoreError::InvalidInput);
                }
                files += 1;
                total += file.byte_length;
            }
            // Text parts come first: a long output is numbered parts, then files.
            None if files == 0 && action.get("attachment").is_none() && action["text"] != "" => {}
            None => return Err(RuntimeStoreError::InvalidInput),
        }
    }
    if files > MAX_FILES || total > MAX_FILE_BYTES {
        return Err(RuntimeStoreError::InvalidInput);
    }
    Ok(())
}
