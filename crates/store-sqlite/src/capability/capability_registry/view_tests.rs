use super::{
    tests::setup,
    thread_asks::tests::{asking_turn, conversation},
};
use crate::{
    capability_registry::{
        tests::{change, grant, health, install, sample, BROWSER},
        RegistryViewer,
    },
    ResourceError,
};
use orkestr_v2_contracts::{
    capability::{registry::*, view::*},
    operator_alerts::{AlertEvent, Severity},
};

const ALERT_TOKEN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn renamed(proposal: CapabilityProposal, id: &str) -> CapabilityProposal {
    let mut value = serde_json::to_value(&proposal).unwrap();
    value["manifest"]["id"] = id.into();
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn chat_view_is_scoped_labelled_and_identical_in_both_channels() {
    let mut lab = setup().await;
    lab.store = lab.store.with_capability_lock_operations(true);
    let chat_a = lab.conversation.clone();
    let chat_b = conversation(&lab, "view-chat-b").await;
    let chat_c = conversation(&lab, "view-chat-c").await;
    lab.store.save_session(BROWSER, &lab.owner).await.unwrap();
    let mut seeded = Vec::new();
    for kind in ["skill", "watcher", "hook", "host_tool"] {
        let proposal = sample(kind, "1.0.0", &chat_a);
        let package = install(&lab.store, &proposal).await;
        if kind != "skill" {
            health(&lab.store, &proposal, &package, ProbeResult::Healthy)
                .await
                .unwrap();
        }
        change(&lab.store, &proposal, LifecycleAction::Activate)
            .await
            .unwrap();
        grant(&lab.store, &proposal, &chat_a, true).await.unwrap();
        seeded.push((proposal, package));
    }
    let only_b = renamed(sample("skill", "3.1.0", &chat_b), "example.only_b");
    install(&lab.store, &only_b).await;
    change(&lab.store, &only_b, LifecycleAction::Activate)
        .await
        .unwrap();
    grant(&lab.store, &only_b, &chat_b, true).await.unwrap();
    // Proposed but never granted anywhere: restricted for everybody.
    let hidden = renamed(sample("skill", "1.0.0", &chat_a), "example.ungranted");
    lab.store
        .propose_capability(BROWSER, &hidden)
        .await
        .unwrap();
    sqlx::query("UPDATE capability_versions SET last_run_at_ms=? WHERE json_extract(manifest,'$.id')='example.host_tool'")
        .bind(crate::conversation_resources::now_ms() - 5 * 60 * 1000)
        .execute(&lab.store.pool)
        .await
        .unwrap();

    let grant_a = lab
        .store
        .issue_agent_timer_grant(&lab.token, &lab.owner, &chat_a)
        .await
        .unwrap()
        .grant;
    let grant_b = lab
        .store
        .issue_agent_timer_grant(&lab.token, &lab.owner, &chat_b)
        .await
        .unwrap()
        .grant;
    let grant_c = lab
        .store
        .issue_agent_timer_grant(&lab.token, &lab.owner, &chat_c)
        .await
        .unwrap()
        .grant;
    for (chat, key) in [(&chat_a, "va"), (&chat_b, "vb"), (&chat_c, "vc")] {
        asking_turn(&lab, chat, key).await;
    }

    // Owner browser and the chat's own agent see the same seeded entries.
    let web_a = lab
        .store
        .chat_capability_view(RegistryViewer::OwnerBrowser(BROWSER), &chat_a, 0)
        .await
        .unwrap();
    let chat_channel_a = lab
        .store
        .chat_capability_view(RegistryViewer::RunningAgent(&grant_a), &chat_a, 0)
        .await
        .unwrap();
    assert_eq!(web_a.capabilities.len(), 4);
    for (web, chat) in web_a.capabilities.iter().zip(&chat_channel_a.capabilities) {
        assert_eq!((&web.id, &web.version), (&chat.id, &chat.version));
        assert_eq!(web.health_label, chat.health_label);
        assert_eq!(web.last_run_label, chat.last_run_label);
        assert_eq!(web.owner.as_str(), "thread:sample-maintainer");
        assert_eq!(web.version.as_str(), "1.0.0");
        assert_eq!(web.lifecycle_label, "Active");
        assert!(web.grant.granted_here);
        assert_eq!(web.grant.other_chats, Some(0));
        assert_eq!(chat.grant.other_chats, None);
        assert!(web.alert.is_none());
    }
    let kinds: Vec<_> = web_a
        .capabilities
        .iter()
        .map(|v| v.kind_label.as_str())
        .collect();
    assert_eq!(kinds, ["Skill", "Watcher", "Hook", "Host tool"]);
    let tool = &web_a.capabilities[3];
    assert_eq!(tool.last_run_label, "Ran 5 min ago");
    assert_eq!(web_a.capabilities[0].last_run_label, "Never run");
    assert_eq!(web_a.capabilities[0].health_label, "No health check");
    assert_eq!(tool.health_label, "Healthy");
    let text = chat_channel_a.caps_reply();
    assert_eq!(text.count, 4);
    assert!(text
        .text
        .contains("example.host_tool 1.0.0 - Host tool, Active, Healthy"));

    // A second principal gets a different view with none of chat A's entries.
    let web_b = lab
        .store
        .chat_capability_view(RegistryViewer::OwnerBrowser(BROWSER), &chat_b, 0)
        .await
        .unwrap();
    let chat_channel_b = lab
        .store
        .chat_capability_view(RegistryViewer::RunningAgent(&grant_b), &chat_b, 0)
        .await
        .unwrap();
    for page in [&web_b, &chat_channel_b] {
        assert_eq!(page.capabilities.len(), 1);
        assert_eq!(page.capabilities[0].id.as_str(), "example.only_b");
        assert_eq!(page.capabilities[0].version.as_str(), "3.1.0");
    }
    let leaked =
        serde_json::to_string(&chat_channel_b).unwrap() + &chat_channel_b.caps_reply().text;
    assert!(!leaked.contains("example.skill") && !leaked.contains(&chat_a.to_string()));
    let leaked_a = serde_json::to_string(&web_a).unwrap();
    assert!(!leaked_a.contains(&chat_b.to_string()) && !leaked_a.contains("only_b"));
    assert!(!leaked_a.contains("example.ungranted"));

    // An ungranted principal sees zero restricted entries in both channels.
    let web_c = lab
        .store
        .chat_capability_view(RegistryViewer::OwnerBrowser(BROWSER), &chat_c, 0)
        .await
        .unwrap();
    let chat_channel_c = lab
        .store
        .chat_capability_view(RegistryViewer::RunningAgent(&grant_c), &chat_c, 0)
        .await
        .unwrap();
    assert!(web_c.capabilities.is_empty() && chat_channel_c.capabilities.is_empty());
    assert_eq!(
        chat_channel_c.caps_reply().text,
        "No capabilities are granted to this chat."
    );
    let token = "1".repeat(64);
    lab.store
        .create_service_credential(BROWSER, "synthetic-hash", "sample adapter", &token)
        .await
        .unwrap()
        .unwrap();
    let adapter = format!("browser:{}", "2".repeat(64));
    lab.store
        .exchange_service_session(&token, &adapter)
        .await
        .unwrap()
        .unwrap();
    for (chat, page) in [
        (&chat_a, &chat_channel_a),
        (&chat_b, &chat_channel_b),
        (&chat_c, &chat_channel_c),
    ] {
        let expected = page.caps_reply();
        let actual = lab
            .store
            .chat_caps_for_session(&adapter, &lab.owner, chat)
            .await
            .unwrap();
        assert_eq!(
            (actual.text, actual.count, actual.more),
            (expected.text, expected.count, expected.more)
        );
    }
    // Another chat's grant cannot read this chat's view, and a revoked grant
    // disappears from the next view.
    assert!(matches!(
        lab.store
            .chat_capability_view(RegistryViewer::RunningAgent(&grant_c), &chat_a, 0)
            .await,
        Err(ResourceError::Unauthorized)
    ));
    assert!(matches!(
        lab.store
            .chat_capability_view(RegistryViewer::OwnerBrowser("browser:expired"), &chat_a, 0)
            .await,
        Err(ResourceError::Unauthorized)
    ));
    grant(&lab.store, &seeded[0].0, &chat_a, false)
        .await
        .unwrap();
    let after = lab
        .store
        .chat_capability_view(RegistryViewer::RunningAgent(&grant_a), &chat_a, 0)
        .await
        .unwrap();
    assert_eq!(after.capabilities.len(), 3);
    std::fs::remove_dir_all(&lab.root).unwrap();
}

#[tokio::test]
async fn failed_capability_links_its_core_alert_case_only_while_failing() {
    let mut lab = setup().await;
    lab.store = lab.store.with_capability_lock_operations(true);
    let chat = lab.conversation.clone();
    lab.store.save_session(BROWSER, &lab.owner).await.unwrap();
    let proposal = sample("watcher", "1.0.0", &chat);
    let package = install(&lab.store, &proposal).await;
    health(&lab.store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&lab.store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    grant(&lab.store, &proposal, &chat, true).await.unwrap();
    lab.store
        .create_alerts_service_credential(BROWSER, "synthetic-hash", "alerts", ALERT_TOKEN)
        .await
        .unwrap()
        .unwrap();
    let alert = AlertEvent {
        source: ALERT_SOURCE.into(),
        name: "example.watcher".into(),
        event_id: "e1".into(),
        severity: Severity::Warn,
        action_item: true,
        case_id: Some("#C-901".into()),
        title: "private alert text".into(),
        what: Some("private detail".into()),
        impact: None,
        action: None,
        link: None,
        occurred_at: None,
        first_seen: None,
        chat: None,
        name_only: false,
    };
    lab.store
        .write_operator_alerts(ALERT_TOKEN, &[alert])
        .await
        .unwrap();
    let view = |store: &crate::Store| {
        let store = store.clone();
        let chat = chat.clone();
        async move {
            store
                .chat_capability_view(RegistryViewer::OwnerBrowser(BROWSER), &chat, 0)
                .await
                .unwrap()
        }
    };
    // Healthy: the firing alert is not attached.
    assert!(view(&lab.store).await.capabilities[0].alert.is_none());
    health(&lab.store, &proposal, &package, ProbeResult::Failed)
        .await
        .unwrap();
    let page = view(&lab.store).await;
    let entry = &page.capabilities[0];
    assert_eq!(entry.health_label, "Failing");
    let case = entry.alert.as_ref().unwrap();
    assert_eq!(case.case_id, "#C-901");
    let wire = serde_json::to_string(&page).unwrap();
    assert!(!wire.contains("private"));
    assert!(entry.summary_line().contains("alert case #C-901"));
    std::fs::remove_dir_all(&lab.root).unwrap();
}
