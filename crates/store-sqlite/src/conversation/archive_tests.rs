use super::*;
use crate::whatsapp::egress::{tests::Case, CorrelatedOutcome};
use orkestr_v2_contracts::SidebarKey;

struct Chat {
    case: Case,
    owner: OwnerId,
    conversation: ConversationId,
}

impl Chat {
    async fn new() -> Self {
        let case = Case::new().await;
        let (owner, conversation): (String, String) =
            sqlx::query_as("SELECT owner_id,conversation_id FROM whatsapp_ingress_bindings")
                .fetch_one(&case.store.pool)
                .await
                .unwrap();
        Self {
            owner: OwnerId(owner.parse().unwrap()),
            conversation: ConversationId(conversation.parse().unwrap()),
            case,
        }
    }

    async fn archive(&self) -> Result<ConversationArchive, ResourceError> {
        self.case
            .store
            .archive_conversation(&self.case.credential, &self.owner, &self.conversation)
            .await
    }

    async fn link(&self) -> String {
        sqlx::query_scalar("SELECT state FROM whatsapp_ingress_bindings")
            .fetch_one(&self.case.store.pool)
            .await
            .unwrap()
    }

    async fn pause(&self) -> Option<i64> {
        self.case
            .store
            .conversation_timer_pause(&self.case.credential, &self.owner, &self.conversation)
            .await
            .unwrap()
    }

    async fn hide(&self, hidden: bool, reason: Option<&str>) -> Result<bool, ResourceError> {
        self.case
            .store
            .set_sidebar_hidden(
                &self.case.credential,
                &self.owner,
                &SidebarKey::V2(self.conversation.clone()),
                hidden,
                reason,
            )
            .await
    }

    async fn listed_hidden(&self) -> bool {
        self.case
            .store
            .sidebar_conversations(&self.case.credential, &self.owner)
            .await
            .unwrap()
            .hidden
            .contains(&format!("v2:{}", self.conversation))
    }
}

#[tokio::test]
async fn archiving_switches_the_link_and_the_timers_off_and_hides_the_chat() {
    let chat = Chat::new().await;
    chat.hide(true, Some("synthetic probe")).await.unwrap();
    let queued = chat.case.queue("reply", "synthetic").await.unwrap();
    for _ in 0..2 {
        let value = chat.archive().await.unwrap();
        assert!(value.archived);
        assert_eq!(value.whatsapp_link, Some(false));
        assert_eq!(chat.link().await, "paused");
        assert_eq!(chat.pause().await, Some(FOREVER_MS));
        assert_eq!(chat.case.state(&queued[0]).await, "refused");
        assert!(chat.listed_hidden().await);
    }
    assert!(chat.case.queue("later", "synthetic").await.is_err());
    // A Core start knows the link; nothing else can remove the entry.
    let links = chat
        .case
        .store
        .archived_whatsapp_links("fixture-account")
        .await
        .unwrap();
    assert_eq!(links, BTreeSet::from(["fixture-binding".to_string()]));
    for hidden in [false, true] {
        assert_eq!(
            chat.hide(hidden, None).await,
            Err(ResourceError::Conflict(ARCHIVED_CONFLICT))
        );
    }
}

/// A message at the leaf when its chat is archived settles for good: it is
/// neither tried again nor left waiting.
#[tokio::test]
async fn a_message_at_the_leaf_is_not_tried_again_after_the_archive() {
    let chat = Chat::new().await;
    let case = &chat.case;
    let send = case.queue("reply", "synthetic").await.unwrap().remove(0);
    let mut observed = Vec::new();
    let pending = case.begin(&send, None).await.unwrap();
    case.send(pending, &mut observed).await.unwrap();
    chat.archive().await.unwrap();
    assert_eq!(case.state(&send).await, "in_flight");
    case.store
        .record_whatsapp_outcome(
            &case.peer,
            &case.route,
            &send,
            &observed[0].attempt_id,
            10,
            &CorrelatedOutcome::Failure {
                code: "transport_unavailable".into(),
                dispatch: "not_attempted".into(),
                retryable_pre_invocation: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(case.state(&send).await, "refused");
}

/// The mark is written by archiving only, and says whether the link was on.
#[tokio::test]
async fn only_archiving_writes_the_mark() {
    let chat = Chat::new().await;
    for reason in [
        ARCHIVED_LINK,
        ARCHIVED_NO_LINK,
        "Archived by the owner; else",
    ] {
        assert_eq!(
            chat.hide(true, Some(reason)).await,
            Err(ResourceError::Invalid)
        );
    }
    let links = || async {
        chat.case
            .store
            .archived_whatsapp_links("fixture-account")
            .await
            .unwrap()
    };
    // A link that was off for another reason is not explained by the archive.
    sqlx::query("UPDATE whatsapp_ingress_bindings SET state='paused'")
        .execute(&chat.case.store.pool)
        .await
        .unwrap();
    assert!(chat.archive().await.unwrap().archived);
    assert!(links().await.is_empty());
    // Nor does any other text make a chat archived.
    sqlx::query("UPDATE sidebar_hidden_entries SET reason='Archived by the owner; else'")
        .execute(&chat.case.store.pool)
        .await
        .unwrap();
    assert!(links().await.is_empty());
    let value = chat
        .case
        .store
        .conversation_archive(&chat.case.credential, &chat.owner, &chat.conversation)
        .await
        .unwrap();
    assert!(!value.archived);
}

/// Nothing new starts in an archived chat: no message, no timer.
#[tokio::test]
async fn an_archived_chat_takes_no_message_and_starts_no_timer() {
    use crate::timers::access::HistoryError;
    use crate::timers::{TimerEnableRequest, TimerImportRequest, TimerSchedule};
    use orkestr_v2_application::{IntakeStore, StoreError};
    use orkestr_v2_contracts::MessageInput;
    let chat = Chat::new().await;
    let store = &chat.case.store;
    let message = |key: &str| MessageInput {
        client_message_id: key.into(),
        text: "synthetic".into(),
    };
    let old = message("before");
    store
        .admit(&chat.owner, &chat.conversation, &old)
        .await
        .unwrap();
    let timer = TimerImportRequest {
        namespace: uuid::Uuid::from_u128(7),
        source_namespace: "synthetic-source".into(),
        source_timer_id: "fake-timer".into(),
        source_enabled: true,
        schedule: TimerSchedule::Interval { every_ms: 60_000 },
    };
    store
        .import_dormant_timer(&chat.case.credential, &chat.owner, &timer)
        .await
        .unwrap();
    chat.archive().await.unwrap();

    assert!(matches!(
        store
            .admit(&chat.owner, &chat.conversation, &message("after"))
            .await,
        Err(StoreError::Archived)
    ));
    // A message accepted before is still answered as accepted.
    assert!(
        store
            .admit(&chat.owner, &chat.conversation, &old)
            .await
            .unwrap()
            .duplicate
    );
    for until in [None, Some(1), Some(FOREVER_MS)] {
        assert_eq!(
            store
                .pause_conversation_timers(
                    &chat.case.credential,
                    &chat.owner,
                    &chat.conversation,
                    until
                )
                .await,
            Err(HistoryError::Archived)
        );
    }
    assert_eq!(chat.pause().await, Some(FOREVER_MS));
    let enabled = store
        .enable_dormant_timer(
            &chat.case.credential,
            &chat.owner,
            &TimerEnableRequest {
                namespace: timer.namespace,
                expected_revision: 1,
                request_key: "fake-enable".into(),
                conversation_id: chat.conversation.clone(),
            },
            1_767_225_600_000,
        )
        .await;
    assert!(
        matches!(enabled, Err(HistoryError::Archived)),
        "{enabled:?}"
    );
}

#[tokio::test]
async fn strangers_are_refused() {
    let chat = Chat::new().await;
    let store = &chat.case.store;
    assert_eq!(
        store
            .archive_conversation("wrong", &chat.owner, &chat.conversation)
            .await,
        Err(ResourceError::Unauthorized)
    );
    assert_eq!(
        store
            .archive_conversation(
                &chat.case.credential,
                &chat.owner,
                &ConversationId(uuid::Uuid::new_v4())
            )
            .await,
        Err(ResourceError::NotFound)
    );
}
