use super::*;
impl Store {
    /// Fresh trusted ingress, distinct from imported evidence. Registration does
    /// not authorize an effect; permission/hold/current route are checked later.
    pub async fn register_automatic_reply_input(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        source_namespace: Uuid,
        identity: &str,
    ) -> Result<AutomaticReplyInputReceipt> {
        let mut tx = self.begin_writer().await?;
        let receipt = self
            .register_automatic_reply_input_in(
                &mut tx,
                credential,
                producer,
                source_namespace,
                identity,
            )
            .await?;
        tx.commit().await.map_err(db)?;
        Ok(receipt)
    }

    pub(crate) async fn register_automatic_reply_input_in(
        &self,
        tx: &mut SqliteConnection,
        credential: &str,
        producer: &AutomaticReplyProducer,
        source_namespace: Uuid,
        identity: &str,
    ) -> Result<AutomaticReplyInputReceipt> {
        if source_namespace.is_nil() || !text(identity, 512) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        producer_in(self, tx, credential, producer).await?;
        let old=sqlx::query("SELECT * FROM automatic_reply_inputs WHERE owner_id=? AND source_namespace=? AND source_identity=?")
            .bind(producer.context.owner.to_string()).bind(source_namespace.to_string()).bind(identity).fetch_optional(&mut *tx).await.map_err(db)?;
        if let Some(row) = old {
            if row.get::<i64, _>("dormant") != 0
                || row.get::<Option<String>, _>("route_id") != Some(producer.route.to_string())
                || row.get::<Option<i64>, _>("route_generation") != Some(producer.generation)
                || row.get::<String, _>("conversation_id") != producer.conversation.to_string()
            {
                return Err(RuntimeStoreError::Conflict);
            }
            return Ok(AutomaticReplyInputReceipt {
                input_id: row.get::<String, _>("id").parse().map_err(db)?,
                conversation_id: producer.conversation.clone(),
                dormant: false,
                never_replay: false,
            });
        }
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO automatic_reply_inputs(id,owner_id,conversation_id,source_namespace,source_identity,route_id,route_generation,provenance_json,dormant,held) VALUES(?,?,?,?,?,?,?,'{}',0,0)")
            .bind(id.to_string()).bind(producer.context.owner.to_string()).bind(producer.conversation.to_string()).bind(source_namespace.to_string()).bind(identity).bind(producer.route.to_string()).bind(producer.generation).execute(&mut *tx).await.map_err(db)?;
        Ok(AutomaticReplyInputReceipt {
            input_id: id,
            conversation_id: producer.conversation.clone(),
            dormant: false,
            never_replay: false,
        })
    }
}
