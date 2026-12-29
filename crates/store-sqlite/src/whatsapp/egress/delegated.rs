//! Preserve the eligible WhatsApp route of an MCP request and queue its exact
//! accepted reply through the native sender's existing outbox.
use super::*;
pub(super) const SOURCE: &str = "b9e8a836-4197-4a2b-9533-645cfedd180a";

pub(crate) async fn register(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    message: &str,
    grant: &str,
) -> Result<()> {
    let candidate = sqlx::query(
        "SELECT r.id,r.generation,r.permission_revision,b.binding_id,b.generation AS binding_generation
           FROM automatic_reply_routes r
           JOIN whatsapp_egress_bindings b ON b.owner_id=r.owner_id AND b.conversation_id=r.conversation_id
             AND b.account_id=r.account_scope
           JOIN whatsapp_ingress_bindings i USING(binding_id)
           JOIN whatsapp_sender_accounts a ON a.account_id=b.account_id
           JOIN production_supervisors supervisor ON supervisor.context_id=r.context_id AND supervisor.incarnation_id=r.incarnation_id
          WHERE r.owner_id=? AND r.conversation_id=? AND r.enabled=1 AND b.enabled=1
            AND a.owner_kind='core' AND i.state='enabled' AND i.grant_generation=b.generation
            AND (b.owner_id,b.conversation_id,b.account_id,b.chat_id,b.chat_kind)
                =(i.owner_id,i.conversation_id,i.account_id,i.chat_id,i.chat_kind)
          LIMIT 2",
    ).bind(owner).bind(conversation).fetch_all(&mut *tx).await.map_err(db)?;
    let [route] = candidate.as_slice() else {
        return Ok(());
    };
    let evidence = serde_json::json!({
        "grant":grant, "permissionRevision":route.get::<i64,_>("permission_revision"),
        "binding":route.get::<&str,_>("binding_id"),
        "bindingGeneration":route.get::<i64,_>("binding_generation"),
    });
    sqlx::query(
        "INSERT INTO automatic_reply_inputs(id,owner_id,conversation_id,source_namespace,
         source_identity,route_id,route_generation,provenance_json,dormant,held)
         VALUES (?,?,?,?,?,?,?,?,0,0)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(owner)
    .bind(conversation)
    .bind(SOURCE)
    .bind(message)
    .bind(route.get::<&str, _>("id"))
    .bind(route.get::<i64, _>("generation"))
    .bind(evidence.to_string())
    .execute(tx)
    .await
    .map_err(db)?;
    Ok(())
}

pub(crate) async fn registered(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    run: &str,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM production_runs run JOIN automatic_reply_inputs p ON
           p.owner_id=run.owner_id AND p.conversation_id=run.conversation_id AND p.source_identity=run.message_id
         WHERE run.id=? AND run.owner_id=? AND run.conversation_id=? AND p.source_namespace=?)",
    ).bind(run).bind(owner).bind(conversation).bind(SOURCE).fetch_one(tx).await.map_err(db)
}

pub(crate) async fn accepted(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    run: &str,
    effect: &str,
    text: &str,
) -> Result<()> {
    if text.trim().is_empty() || text.trim() == "NO_REPLY" {
        return Ok(());
    }
    let Some(route) = sqlx::query(
        "SELECT p.id AS input_id,b.*,r.permission_revision
           FROM production_runs run
           JOIN automatic_reply_inputs p ON p.owner_id=run.owner_id AND p.conversation_id=run.conversation_id
             AND p.source_identity=run.message_id
           JOIN delegated_agent_grants g ON g.grant_id=json_extract(p.provenance_json,'$.grant')
             AND g.owner_id=p.owner_id AND g.revoked_at_ms IS NULL AND g.expires_at_ms>unixepoch()*1000
           JOIN automatic_reply_routes r ON r.id=p.route_id AND r.generation=p.route_generation
             AND r.owner_id=p.owner_id AND r.conversation_id=p.conversation_id AND r.context_id=run.context_id
             AND r.incarnation_id=run.incarnation_id AND r.enabled=1
             AND r.permission_revision=json_extract(p.provenance_json,'$.permissionRevision')
           JOIN whatsapp_egress_bindings b ON b.binding_id=json_extract(p.provenance_json,'$.binding')
             AND b.generation=json_extract(p.provenance_json,'$.bindingGeneration')
             AND b.owner_id=p.owner_id AND b.conversation_id=p.conversation_id AND b.account_id=r.account_scope
           JOIN whatsapp_ingress_bindings i USING(binding_id)
           JOIN whatsapp_sender_accounts a ON a.account_id=b.account_id
          WHERE run.id=? AND run.owner_id=? AND run.conversation_id=? AND p.source_namespace=?
            AND p.dormant=0 AND p.held=0 AND b.enabled=1 AND a.owner_kind='core'
            AND i.state='enabled' AND i.grant_generation=b.generation
            AND (b.owner_id,b.conversation_id,b.account_id,b.chat_id,b.chat_kind)
                =(i.owner_id,i.conversation_id,i.account_id,i.chat_id,i.chat_kind)
            AND NOT EXISTS(SELECT 1 FROM whatsapp_sends s WHERE s.automatic_reply_input_id=p.id)
            AND NOT EXISTS(SELECT 1 FROM automatic_reply_sends s WHERE s.input_id=p.id)",
    ).bind(run).bind(owner).bind(conversation).bind(SOURCE)
     .fetch_optional(&mut *tx).await.map_err(db)? else {return Ok(());};
    let body = serde_json::json!({"type":"message","text":text}).to_string();
    if body.len() > MAX_FRAME {
        return Ok(());
    }
    let gate = super::plan::delegated_gate_in(&mut *tx, &route).await?;
    if matches!(gate, super::plan::DelegatedGate::Refused) {
        // Managed or under an open cut without membership: never send unplanned.
        return Ok(());
    }
    // A planned send carries the plan's export ID as its effect.
    let export_id = format!("delegated-{}", &crate::digest(effect)[..32]);
    let effect = if matches!(gate, super::plan::DelegatedGate::Planned) {
        export_id.as_str()
    } else {
        effect
    };
    let binding = route.get::<&str, _>("binding_id");
    let sequence: i64 = sqlx::query_scalar(
        "UPDATE whatsapp_egress_bindings SET last_send_sequence=last_send_sequence+1
         WHERE binding_id=? RETURNING last_send_sequence",
    )
    .bind(binding)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let send_id = Uuid::new_v4().simple().to_string();
    sqlx::query(
        "INSERT INTO whatsapp_sends(send_id,binding_id,binding_generation,permission_revision,
         automatic_reply_input_id,owner_id,conversation_id,account_id,chat_id,chat_kind,
         source_effect_id,part_index,sequence,action_json,action_sha256,state,created_ms,updated_ms)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,0,?,?,?,'queued',unixepoch()*1000,unixepoch()*1000)",
    )
    .bind(&send_id)
    .bind(binding)
    .bind(route.get::<i64, _>("generation"))
    .bind(route.get::<i64, _>("permission_revision"))
    .bind(route.get::<&str, _>("input_id"))
    .bind(owner)
    .bind(conversation)
    .bind(route.get::<&str, _>("account_id"))
    .bind(route.get::<&str, _>("chat_id"))
    .bind(route.get::<&str, _>("chat_kind"))
    .bind(effect)
    .bind(sequence)
    .bind(&body)
    .bind(crate::digest(&body))
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if matches!(gate, super::plan::DelegatedGate::Planned) {
        let input = Uuid::parse_str(route.get::<&str, _>("input_id"))
            .map_err(|_| RuntimeStoreError::InvalidInput)?;
        super::plan::plan_delegated_send_in(tx, &route, input, &send_id, &export_id, &body).await?;
    }
    Ok(())
}
