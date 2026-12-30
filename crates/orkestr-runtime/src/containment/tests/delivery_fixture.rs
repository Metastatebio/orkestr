//! One started parent run in a real Store, shared by the owned-writer tests.
use orkestr_v2_application::{runtime::*, IntakeStore};
use orkestr_v2_contracts::{ConversationId, MessageInput, OwnerId};
use orkestr_v2_store_sqlite::*;
use std::{path::PathBuf, time::Duration};

pub(super) struct Core {
    pub store: Store,
    pub root: PathBuf,
    pub bound: Store,
    pub token: String,
    pub owner: OwnerId,
    pub conversation: ConversationId,
}

impl Core {
    pub(super) async fn new(label: &str) -> Self {
        let root =
            PathBuf::from(std::env::var_os("ORKESTR_V2_HOME").expect("isolated synthetic home"))
                .join(format!("runtime-{label}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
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
                    namespace: "synthetic-delivery".into(),
                    supervisor_key: "synthetic-parent".into(),
                    takeover: ProductionTakeover::First,
                },
            )
            .await
            .unwrap();
        Self {
            store,
            root,
            bound,
            token,
            owner,
            conversation,
        }
    }

    pub(super) async fn started_parent(&self) -> Box<ConsumedProviderDispatch> {
        let deep = self
            .bound
            .ensure_role_bindings(&self.owner, &self.conversation)
            .await
            .unwrap()
            .deep;
        let binding = self
            .bound
            .confirm_native_session(NativeSessionConfirmation {
                session_id: deep.session_id,
                expected_generation: deep.generation,
                native_session_id: "synthetic-parent-native".into(),
                protocol_version: "codex-rpc-1".into(),
                source_event_key: "synthetic-ready".into(),
            })
            .await
            .unwrap();
        self.store
            .admit(
                &self.owner,
                &self.conversation,
                &MessageInput {
                    client_message_id: "synthetic-input".into(),
                    text: "synthetic parent task".into(),
                },
            )
            .await
            .unwrap();
        let claim = self
            .bound
            .claim_next(
                &self.owner,
                &self.conversation,
                &binding.session_id,
                Duration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        let admitted = self
            .bound
            .admit_run(&claim, &binding.session_id, binding.generation, "parent")
            .await
            .unwrap();
        let parent = self.dispatched(&admitted, "parent-dispatch").await;
        self.started(parent.provider()).await;
        parent
    }

    pub(super) async fn dispatched(
        &self,
        admitted: &RunAdmissionResult,
        key: &str,
    ) -> Box<ConsumedProviderDispatch> {
        let DispatchClaimResult::Reserved(reservation) = self
            .bound
            .claim_provider_dispatch(admitted, key)
            .await
            .unwrap()
        else {
            panic!("dispatch reservation")
        };
        let ExecutionConsumption::Dispatch(dispatch) =
            self.bound.consume_execution(&reservation).await.unwrap()
        else {
            panic!("dispatch")
        };
        dispatch
    }

    pub(super) async fn started(&self, p: &ProviderAdmission) {
        self.bound
            .append_provider_event(
                &self.owner,
                p,
                &ProviderEventInput {
                    run_id: p.run.run_id.clone(),
                    session_id: p.run.session_id.clone(),
                    lease_generation: p.run.lease_generation,
                    dispatch_fence: p.run.dispatch_fence,
                    sequence: 1,
                    event: ProviderEvent::Started,
                },
            )
            .await
            .unwrap();
    }
}
