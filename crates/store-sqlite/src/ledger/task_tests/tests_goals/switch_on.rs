//! The agent switches goals on only with the owner's own message, and never against him.
use super::*;
use orkestr_v2_contracts::{
    InputAuthor, MessageId, MessageRevisionKind, MessageRevisionRequest, MessageRevisionSource,
};

const OWNER: Option<InputAuthor> = Some(InputAuthor::Owner);

fn on(message: Uuid) -> LedgerCommand {
    command(json!({"kind": "goals.on", "source_message_id": message}))
}

/// WhatsApp knows no finer time than the second: past everything typed so far.
async fn a_moment() {
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
}

/// The owner edits or deletes his message on WhatsApp: the id of the notice.
async fn revise(lab: &Lab, message: Uuid, text: Option<&str>) -> Uuid {
    let request = MessageRevisionRequest {
        request_key: format!("revise-{message}-{}", text.unwrap_or_default().len()),
        kind: if text.is_some() {
            MessageRevisionKind::Edit
        } else {
            MessageRevisionKind::Delete
        },
        text: text.map(str::to_owned),
        source: MessageRevisionSource::Whatsapp,
        expected_revision: None,
        part: false,
    };
    let (adapter, owner) = (lab.case.adapter(), lab.case.owner());
    lab.store()
        .revise_owner_message(adapter, owner, &lab.c, &MessageId(message), &request)
        .await
        .unwrap()
        .notice_message_id
        .0
}

async fn refused(lab: &Lab, key: &str, message: Uuid, code: &str) {
    let result = lab.agent(key, on(message)).await;
    assert!(
        matches!(&result, Err(ResourceError::Conflict(found)) if *found == code),
        "{key}: {result:?}"
    );
    assert!(!page(lab).await.goals_enabled, "{key}");
}

#[tokio::test]
async fn only_a_message_the_owner_wrote_switches_goals_on() {
    let lab = Lab::new().await;
    enabled(&lab, true).await.unwrap();
    enabled(&lab, false).await.unwrap();
    // Text of a service session, which nothing proves the owner typed.
    let connector = lab.message("connector", "Goals on", OWNER).await;
    received_by_core(lab.store()).await;
    let member = lab
        .message("member", "Goals on", Some(InputAuthor::Member))
        .await;
    let deleted = lab.message("deleted", "Goals on", OWNER).await;
    let notice = revise(&lab, deleted, None).await;
    for (key, message) in [
        ("connector", connector),
        ("member", member),
        ("deleted", deleted),
        ("notice", notice),
        ("invented", Uuid::new_v4()),
    ] {
        refused(&lab, key, message, "ledger_source_not_owner").await;
    }

    // He may ask for all his chats in one of them.
    let other = lab.case.conversation("Synthetic-Other").await;
    let asked = lab
        .case
        .message(&other, "asked", "Goals in every chat", OWNER, true)
        .await;
    assert!(matches!(
        lab.owner("owner", on(asked)).await,
        Err(ResourceError::Invalid)
    ));
    assert!(lab.agent("on", on(asked)).await.unwrap().applied);
    assert!(page(&lab).await.goals_enabled);
    let again = lab.agent("again", on(asked)).await.unwrap();
    assert_eq!(
        (again.applied, again.note.as_deref()),
        (false, Some("unchanged"))
    );
    let recorded = format!(
        "SELECT count(*) FROM ledger_goal_events WHERE event='goals.enabled' AND actor='agent'
         AND agent_run_id='{}' AND json_extract(source_fact,'$.source_message_id')='{asked}'",
        lab.run
    );
    assert_eq!(lab.count(&recorded).await, 1);
    lab.finish().await;
}

#[tokio::test]
async fn the_owners_later_switch_off_wins() {
    let lab = Lab::new().await;
    received_by_core(lab.store()).await;
    let asked = lab.message("asked", "Goals on", OWNER).await;
    assert!(lab.agent("on", on(asked)).await.unwrap().applied);
    a_moment().await;
    enabled(&lab, false).await.unwrap();
    refused(&lab, "old-message", asked, "ledger_goals_off_by_owner").await;
    // The same command again only returns its stored receipt.
    assert!(lab.agent("on", on(asked)).await.unwrap().duplicate);
    assert!(!page(&lab).await.goals_enabled);
    // An edited message counts by its last edit only.
    let draft = lab.message("draft", "Goals", OWNER).await;
    let edited = revise(&lab, draft, Some("Goals on")).await;
    let newer = revise(&lab, draft, Some("Goals on again")).await;
    for (key, message) in [("draft", draft), ("edited", edited)] {
        refused(&lab, key, message, "ledger_source_not_owner").await;
    }
    assert!(lab.agent("newer", on(newer)).await.unwrap().applied);
    assert!(page(&lab).await.goals_enabled);
    lab.finish().await;
}
