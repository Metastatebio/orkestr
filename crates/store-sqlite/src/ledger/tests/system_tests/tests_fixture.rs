//! Shared fixture of the ledger tests: an enrolled conversation whose Deep
//! turn is running, with its agent grant and an owner session.
use super::*;
use crate::production_runtime::ledger_fixture::LedgerCase;
use orkestr_v2_contracts::InputAuthor;
use std::time::Duration;

pub(super) struct Lab {
    pub case: LedgerCase,
    pub c: ConversationId,
    pub grant: String,
    pub run: Uuid,
    /// The input message the running turn was admitted for.
    pub input: Uuid,
}

pub(super) fn env(id: &str, command: LedgerCommand) -> LedgerCommandEnvelope {
    LedgerCommandEnvelope {
        command_id: id.into(),
        command,
    }
}

pub(super) fn create(key: &str) -> TaskCreate {
    TaskCreate {
        task_key: key.into(),
        title: format!("Task {key}"),
        outcome: "A finished synthetic report".into(),
        acceptance: "The report opens and has three sections".into(),
        priority: None,
        deadline_ms: None,
        deadline_timezone: None,
        parent_task_id: None,
        lifecycle: None,
        registration: None,
    }
}

pub(super) fn ask(key: &str, task: Option<LedgerTaskId>) -> RequestOpen {
    RequestOpen {
        request_key: key.into(),
        task_id: task,
        request_kind: RequestKind::Information,
        question: format!("Which value for {key}?"),
        context: None,
        options: vec![],
        recommended: None,
        after_answer: "Continue the report.".into(),
        blocking: true,
        action: None,
        expires_ms: None,
    }
}

pub(super) fn approval(key: &str, task: Option<LedgerTaskId>, digest: char) -> RequestOpen {
    RequestOpen {
        request_kind: RequestKind::Approval,
        action: Some(ApprovalAction {
            digest: digest.to_string().repeat(64),
            summary: "Send version 3 to the synthetic buyer".into(),
        }),
        ..ask(key, task)
    }
}

pub(super) fn text(value: &str) -> ResponseValue {
    ResponseValue::Text { text: value.into() }
}

pub(super) fn respond(
    request: LedgerRequestId,
    revision: i64,
    value: ResponseValue,
) -> LedgerCommand {
    LedgerCommand::RequestRespond(RequestRespond {
        request_id: request,
        expected_request_revision: revision,
        response: value,
        source: None,
    })
}

pub(super) fn bind(
    request: LedgerRequestId,
    revision: i64,
    value: ResponseValue,
    message: Uuid,
) -> LedgerCommand {
    LedgerCommand::RequestBindMessage(RequestBindMessage {
        request_id: request,
        expected_request_revision: revision,
        response: value,
        source_message_id: message,
        covers_several: false,
    })
}

pub(super) fn control(
    task: LedgerTaskId,
    operation: TaskControlOp,
    source: Option<Uuid>,
) -> LedgerCommand {
    LedgerCommand::TaskControl(TaskControlCommand {
        task_id: task,
        expected_revision: None,
        operation,
        until_ms: None,
        reason: None,
        source_message_id: source,
    })
}

pub(super) fn complete(task: LedgerTaskId) -> LedgerCommand {
    LedgerCommand::TaskComplete(TaskComplete {
        task_id: task,
        expected_revision: None,
        summary: "Report published".into(),
        evidence: vec![Evidence {
            kind: EvidenceKind::Artifact,
            reference: "reports/synthetic.pdf".into(),
            sha256: Some("c".repeat(64)),
            validation: "opened and counted three sections".into(),
        }],
    })
}

/// Now by the test's clock (UTC ms).
pub(super) fn lab_now() -> i64 {
    now_ms()
}

pub(super) fn wait(task: LedgerTaskId, until_ms: i64) -> LedgerCommand {
    LedgerCommand::TaskWait(TaskWait {
        task_id: task,
        until_ms,
        timezone: "Europe/Berlin".into(),
        reason: "The synthetic buyer answers on Fridays".into(),
    })
}

/// A `fact` dependency, or a `task_outcome` one when `upstream` is given.
pub(super) fn record(
    task: LedgerTaskId,
    key: &str,
    upstream: Option<LedgerTaskId>,
) -> LedgerCommand {
    LedgerCommand::DependencyRecord(DependencyRecord {
        task_id: task,
        dependency_key: key.into(),
        dependency_kind: if upstream.is_some() {
            DependencyKind::TaskOutcome
        } else {
            DependencyKind::Fact
        },
        upstream_task_id: upstream,
        description: format!("The synthetic condition {key} holds"),
    })
}

pub(super) fn satisfy(task: LedgerTaskId, key: &str) -> LedgerCommand {
    LedgerCommand::DependencySatisfy(DependencySatisfy {
        task_id: task,
        dependency_key: key.into(),
        evidence: vec![Evidence {
            kind: EvidenceKind::Link,
            reference: format!("synthetic://{key}"),
            sha256: None,
            validation: "checked the synthetic source".into(),
        }],
        reason: format!("{key} was confirmed"),
    })
}

/// A chat from before Core took chats in by itself: as if it never joined.
pub async fn not_in_list(store: &Store, c: &ConversationId) {
    for table in [
        "ledger_enrollments",
        "ledger_enrollment_policy",
        "ledger_system_limits",
    ] {
        sqlx::query(&format!("DELETE FROM {table} WHERE conversation_id=?"))
            .bind(c.to_string())
            .execute(&store.pool)
            .await
            .unwrap();
    }
}

impl Lab {
    /// An enrolled conversation with a running Deep turn and its grant.
    pub async fn new() -> Self {
        Self::named("Ledger").await
    }
    pub async fn named(title: &str) -> Self {
        let case = LedgerCase::new().await;
        let c = case.conversation(title).await;
        let grant = case.grant(&c).await;
        case.running_turn(&c, "turn-1").await;
        let (run, input) = case.running_run(&c).await;
        // As the chats that joined by hand: default limits, with the footer.
        sqlx::query(
            "INSERT INTO ledger_enrollments(owner_id,conversation_id,enrolled_ms) VALUES(?,?,?)",
        )
        .bind(case.owner().to_string())
        .bind(c.to_string())
        .bind(now_ms())
        .execute(&case.store().pool)
        .await
        .unwrap();
        Self {
            case,
            c,
            grant,
            run,
            input,
        }
    }
    pub fn store(&self) -> &Store {
        self.case.store()
    }
    pub async fn agent(&self, id: &str, command: LedgerCommand) -> Result<LedgerReceipt> {
        self.store()
            .ledger_agent_command(&self.grant, &self.c, &env(id, command))
            .await
    }
    pub async fn owner(&self, id: &str, command: LedgerCommand) -> Result<LedgerReceipt> {
        self.store()
            .ledger_owner_command(self.case.browser(), self.case.owner(), &env(id, command))
            .await
    }
    /// The owner caller a WhatsApp intake would use (PR-D) for its own message.
    pub async fn whatsapp(
        &self,
        id: &str,
        command: LedgerCommand,
        message: Uuid,
    ) -> Result<LedgerReceipt> {
        let caller = Caller::Owner {
            owner: self.case.owner().clone(),
            channel: LedgerChannel::Whatsapp,
            source_message: Some(message),
            binding: Some(MessageBinding::ReplyQuote),
        };
        let mut tx = self
            .store()
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .unwrap();
        let receipt = ledger_apply(&mut tx, &caller, &env(id, command)).await?;
        tx.commit().await.unwrap();
        Ok(receipt)
    }
    pub async fn task(&self, key: &str) -> LedgerTaskId {
        let receipt = self
            .agent(
                &format!("create-{key}"),
                LedgerCommand::TaskCreate(create(key)),
            )
            .await
            .unwrap();
        receipt.task.unwrap().id
    }
    pub async fn open(&self, id: &str, request: RequestOpen) -> RequestRef {
        let receipt = self
            .agent(id, LedgerCommand::RequestOpen(request))
            .await
            .unwrap();
        receipt.request.unwrap()
    }
    /// A message of the conversation, admitted a little after everything so far.
    pub async fn message(&self, key: &str, text: &str, author: Option<InputAuthor>) -> Uuid {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let id = self.case.message(&self.c, key, text, author, true).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        id
    }
    /// Finish the running turn and start the next one with the queued input(s).
    pub async fn next_turn(&mut self, key: &str) {
        self.case.next_turn(&self.c, key).await;
        (self.run, self.input) = self.case.running_run(&self.c).await;
    }
    pub async fn detail(&self, task: LedgerTaskId) -> LedgerTaskDetail {
        self.store()
            .ledger_task_detail(self.case.browser(), self.case.owner(), &task)
            .await
            .unwrap()
    }
    pub async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.store().pool)
            .await
            .unwrap()
    }
    pub async fn finish(self) {
        self.case.finish().await;
    }
}

/// The owner's WhatsApp messages and edits of this test also have the admitted
/// event of Core's own intake, without which they approve nothing. They were
/// typed in the next second, since WhatsApp knows no finer time.
pub(super) async fn received_by_core(store: &Store) {
    let event = |table: &str, when: &str, kind: &str, message: &str, revision: &str, from: &str| {
        format!(
            "CREATE TRIGGER synthetic_{table} AFTER INSERT ON {table} WHEN {when} BEGIN
             INSERT OR IGNORE INTO whatsapp_transport_accounts(account_id,peer_id) VALUES('synthetic','synthetic');
             INSERT OR IGNORE INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id,pending_limit)
              SELECT 'binding-'||m.conversation_id,'synthetic','chat-'||m.conversation_id,'group',m.owner_id,m.conversation_id,8 {from};
             INSERT OR IGNORE INTO whatsapp_ingress_aliases(binding_id,sender_id,participant_id,role,label)
              SELECT 'binding-'||m.conversation_id,'sender','participant','owner','Owner' {from};
             INSERT INTO whatsapp_ingress_events(binding_id,event_id,provider_message_id,sequence,kind,sender_id,participant_id,author_role,author_label,from_me,expects_media,accepted_epoch,grant_generation,observed_at_ms,state,metadata_sha256,content_sha256,receipt_json,message_id,accepted_event_id,revision_id)
              SELECT 'binding-'||m.conversation_id,'{kind}-'||NEW.rowid,m.id,printf('%019d',1+(SELECT count(*) FROM whatsapp_ingress_events)),'{kind}','sender','participant','owner','Owner',0,0,printf('%019d',1),1,
               printf('%019d',(unixepoch('now')+1)*1000),'admitted',printf('%064d',0),printf('%064d',0),'{{}}',{message},{revision} {from};
             END;"
        )
    };
    let message = event(
        "message_request_sources",
        "NEW.owner_input_source='whatsapp_adapter'",
        "message",
        "m.id,(SELECT id FROM events WHERE message_id=m.id AND kind='message_accepted')",
        "NULL",
        "FROM messages m WHERE m.id=NEW.message_id",
    );
    let edit = event(
        "message_revisions",
        "NEW.source='whatsapp'",
        "edit",
        "NULL,NULL",
        "NEW.id",
        "FROM messages m WHERE m.id=NEW.target_message_id",
    );
    sqlx::raw_sql(&format!("{message}{edit}"))
        .execute(&store.pool)
        .await
        .unwrap();
}
