use orkestr_v2_application::runtime::{
    ProductionSupervisorConfig, ProductionTakeover, ProviderKind,
};
use orkestr_v2_contracts::whatsapp_transport::Scope;
use orkestr_v2_contracts::{
    agent_attachment_marker, AttachmentBundle, AttachmentContent, AttachmentImportRequest,
    AttachmentManifest, AttachmentReference, AttachmentReferenceMapping, AttachmentState,
    AutomaticReplyPermissionRequest, ConversationId, OwnerId, AGENT_ATTACHMENT_REQUEST_PREFIX,
};
use orkestr_v2_store_sqlite::{
    whatsapp_egress::SenderPeer, whatsapp_ingress::AccountGrant, AutomaticReplyProducer, Store,
};
use sha2::{Digest, Sha256};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use std::path::PathBuf;
use uuid::Uuid;

const ACCOUNT: &str = "synthetic-account";
const PEER: &str = "synthetic-peer";
pub const MEDIA: &[u8] = b"synthetic exported attachment";

pub struct Case {
    pub root: PathBuf,
    pub store: Store,
    pub bound: Store,
    pub token: String,
    pub owner: OwnerId,
    pub conversation: ConversationId,
    pub producer: AutomaticReplyProducer,
    pub input: Uuid,
}
impl Case {
    pub async fn new(enabled: bool) -> Self {
        let root = PathBuf::from(std::env::var_os("ORKESTR_V2_HOME").expect("isolated home"))
            .join(format!("automatic-reply-socket-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
        let conversation = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let owner = store
            .credentials("synthetic-owner")
            .await
            .unwrap()
            .unwrap()
            .0;
        let token = "ab".repeat(32);
        store.save_session(&token, &owner).await.unwrap();
        let bound = store
            .authorize_supervisor(
                &token,
                ProductionSupervisorConfig {
                    provider: ProviderKind::Codex,
                    namespace: "synthetic-reply".into(),
                    supervisor_key: "synthetic-supervisor".into(),
                    takeover: ProductionTakeover::First,
                },
            )
            .await
            .unwrap();
        let producer = bound
            .bind_automatic_reply_route(&token, &conversation, Uuid::new_v4(), ACCOUNT, 0)
            .await
            .unwrap();
        let input = bound
            .register_automatic_reply_input(&token, &producer, Uuid::new_v4(), "synthetic-input")
            .await
            .unwrap()
            .input_id;
        let c = Self {
            root,
            store,
            bound,
            token,
            owner,
            conversation,
            producer,
            input,
        };
        if enabled {
            c.permission(true, 0, "enable").await;
        }
        c
    }
    pub async fn permission(&self, enabled: bool, revision: i64, key: &str) {
        self.store
            .set_automatic_reply_permission_authenticated(
                &self.token,
                &self.conversation,
                &AutomaticReplyPermissionRequest {
                    route_id: self.producer.route_id(),
                    expected_route_generation: self.producer.route_generation(),
                    expected_permission_revision: revision,
                    request_key: key.into(),
                    enabled,
                },
            )
            .await
            .unwrap();
    }

    pub async fn provision_whatsapp(&self) -> Scope {
        let scope: Scope = serde_json::from_value(serde_json::json!({
            "binding_id": "synthetic-binding", "account_id": ACCOUNT,
            "chat_id": "123@g.us", "chat_kind": "group",
        }))
        .unwrap();
        self.store
            .grant_whatsapp_account(&AccountGrant {
                account_id: ACCOUNT,
                peer_id: PEER,
                enabled: true,
            })
            .await
            .unwrap();
        // Provision the synthetic binding and completed handoff in this fixture database.
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(self.root.join("core.sqlite3")),
        )
        .await
        .unwrap();
        let mut tx = db.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state)
             VALUES(?,0,'core','inactive')",
        )
        .bind(ACCOUNT)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,
                 owner_id,conversation_id,state,pending_limit)
             VALUES(?,?,?,'group',?,?,'enabled',8)",
        )
        .bind(scope.binding_id.as_str())
        .bind(ACCOUNT)
        .bind(scope.chat_id.as_str())
        .bind(self.owner.to_string())
        .bind(self.conversation.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_egress_bindings(binding_id,owner_id,conversation_id,
                 account_id,chat_id,chat_kind,generation,enabled)
             SELECT binding_id,owner_id,conversation_id,account_id,chat_id,chat_kind,grant_generation,1
             FROM whatsapp_ingress_bindings WHERE binding_id=?",
        )
        .bind(scope.binding_id.as_str())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        db.close().await.unwrap();
        scope
    }

    pub async fn install_peer(&self) -> SenderPeer {
        let epoch = self
            .store
            .begin_whatsapp_session(PEER, ACCOUNT)
            .await
            .unwrap();
        let peer = SenderPeer {
            account_id: ACCOUNT.into(),
            grant_id: PEER.into(),
            epoch: epoch.try_into().unwrap(),
        };
        self.store.install_whatsapp_sender(&peer).await.unwrap();
        peer
    }

    pub async fn export_attachment(&self) -> String {
        self.export_attachment_with_ids(Uuid::new_v4(), Uuid::new_v4())
            .await
    }

    pub async fn export_attachment_with_ids(
        &self,
        manifest_id: Uuid,
        reference_id: Uuid,
    ) -> String {
        self.export_file(
            manifest_id,
            reference_id,
            ("fixture.txt", "text/plain"),
            MEDIA,
        )
        .await
    }

    /// Import `bytes` as an agent attachment and write its delivery copy.
    pub async fn export_file(
        &self,
        manifest_id: Uuid,
        reference_id: Uuid,
        (filename, media_type): (&str, &str),
        bytes: &[u8],
    ) -> String {
        let digest = format!("{:x}", Sha256::digest(bytes));
        let source = AttachmentReference {
            reference_id: Uuid::new_v4(),
            message_id: None,
            filename: filename.into(),
            media_type: media_type.into(),
            byte_length: bytes.len() as u64,
            sha256: digest.clone(),
            state: AttachmentState::Available,
        };
        let target = AttachmentReference {
            reference_id,
            ..source.clone()
        };
        self.store
            .import_attachment_bundle_authenticated(
                &self.token,
                &self.owner,
                &self.conversation,
                &AttachmentImportRequest {
                    request_key: format!("{AGENT_ATTACHMENT_REQUEST_PREFIX}{filename}"),
                    source: AttachmentBundle {
                        manifest: AttachmentManifest {
                            schema_version: 1,
                            manifest_id: Uuid::new_v4(),
                            owner_id: self.owner.clone(),
                            conversation_id: ConversationId(Uuid::new_v4()),
                            references: vec![source.clone()],
                        },
                        contents: vec![AttachmentContent {
                            reference_id: source.reference_id,
                            bytes: bytes.to_vec(),
                        }],
                    },
                    target_manifest: AttachmentManifest {
                        schema_version: 1,
                        manifest_id,
                        owner_id: self.owner.clone(),
                        conversation_id: self.conversation.clone(),
                        references: vec![target.clone()],
                    },
                    mapping: vec![AttachmentReferenceMapping {
                        source_reference_id: source.reference_id,
                        target_reference_id: target.reference_id,
                    }],
                },
            )
            .await
            .unwrap();
        let export = self.root.join(self.conversation.to_string());
        std::fs::create_dir_all(&export).unwrap();
        let extension = filename.rsplit_once('.').unwrap().1.to_lowercase();
        std::fs::write(export.join(format!("{digest}.{extension}")), bytes).unwrap();
        agent_attachment_marker(manifest_id, target.reference_id, &target.filename)
    }

    pub async fn cleanup(self) {
        self.bound.close().await;
        self.store.close().await;
        std::fs::remove_dir_all(self.root).unwrap();
    }
}
