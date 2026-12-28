use super::super::tests::Case;
use super::*;

const NAMESPACE: Uuid = Uuid::from_u128(0x7c2e9b14_6d3a_4f8e_a1b5_9e0d4c7f2a68);

fn text(body: &str) -> ReplyPart {
    ReplyPart {
        action_json: serde_json::json!({"type": "message", "text": body}).to_string(),
        file: None,
    }
}

async fn queue(f: &Case, kind: &str, identity: &str, bodies: &[&str]) -> Vec<String> {
    let input = f
        .handle
        .register_automatic_reply_input(&f.credential, &f.producer, NAMESPACE, identity)
        .await
        .unwrap()
        .input_id;
    let parts: Vec<ReplyPart> = bodies.iter().map(|body| text(body)).collect();
    f.handle
        .queue_whatsapp_reply(
            &f.credential,
            &f.producer,
            input,
            &f.route,
            &format!("whatsapp-egress:{kind}:{identity}"),
            &parts,
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn ledger_reads_outputs_by_identity_with_their_evidence() {
    let f = Case::new().await;
    let progress = queue(&f, "web_progress", "p-1", &["note"]).await;
    let answer = queue(&f, "web_answer", "a-1", &["(1/2) one", "(2/2) two"]).await;
    let all = f
        .handle
        .whatsapp_egress_ledger(&f.credential, &f.producer, &f.route, 0, 50)
        .await
        .unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].kind.as_deref(), Some("web_progress"));
    assert_eq!(all[0].identity.as_deref(), Some("p-1"));
    assert_eq!(all[0].source_identity, "p-1");
    assert_eq!(all[0].source_namespace, NAMESPACE.to_string());
    assert_eq!(
        all.iter()
            .map(|r| (r.part_index, r.sequence))
            .collect::<Vec<_>>(),
        vec![(0, 1), (0, 2), (1, 3)]
    );
    assert!(all.iter().all(|r| r.state == "queued" && !r.attempted));
    assert!(all
        .iter()
        .all(|r| r.created_ms > 0 && r.accepted_ms.is_none()));
    let page = f
        .handle
        .whatsapp_egress_ledger(&f.credential, &f.producer, &f.route, 1, 1)
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].send_id, answer[0]);

    // A delivered receipt on the first attempt shows as evidence.
    let pending = f.begin(&progress[0], None).await.unwrap();
    let mut seen = Vec::new();
    f.send(pending, &mut seen).await.unwrap();
    let attempt: String =
        sqlx::query_scalar("SELECT attempt_id FROM whatsapp_send_attempts WHERE send_id=?")
            .bind(&progress[0])
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
    for (id, outcome, at) in [("e1", "accepted", 1_000), ("e2", "delivered", 2_000)] {
        sqlx::query(
            "INSERT INTO whatsapp_send_evidence(evidence_id,account_id,chat_id,observed_epoch,
                provider_message_id,attempt_id,kind,outcome,observation_json,observed_ms,received_ms)
             VALUES(?,'fixture-account','123@g.us',1,'wamid-1',?,'receipt',?,'{}',?,?)",
        )
        .bind(id)
        .bind(&attempt)
        .bind(outcome)
        .bind(at)
        .bind(at)
        .execute(&f.store.pool)
        .await
        .unwrap();
    }
    let effects = vec![
        "whatsapp-egress:web_progress:p-1".to_owned(),
        "whatsapp-egress:missing:x".to_owned(),
    ];
    let found = f
        .handle
        .whatsapp_egress_outputs(&f.credential, &f.producer, &f.route, &effects)
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert!(found[0].attempted);
    assert_eq!(found[0].accepted_ms, Some(1_000));
    assert_eq!(found[0].delivered_ms, Some(2_000));
    assert_eq!(
        parse_effect("whatsapp-egress:heartbeat:abc#1"),
        Some(("heartbeat", "abc#1"))
    );
    assert_eq!(parse_effect("other:heartbeat:abc"), None);
}

#[tokio::test]
async fn withdrawal_refuses_only_whole_unsent_outputs() {
    let f = Case::new().await;
    let started = queue(&f, "heartbeat", "h-1", &["one"]).await;
    let partial = queue(&f, "web_progress", "p-1", &["(1/2) a", "(2/2) b"]).await;
    // The first output has an attempt and stays whole; the second is unsent.
    let _pending = f.begin(&started[0], None).await;
    let effects = vec![
        "whatsapp-egress:heartbeat:h-1".to_owned(),
        "whatsapp-egress:web_progress:p-1".to_owned(),
    ];
    let withdrawn = f
        .handle
        .withdraw_whatsapp_outputs(&f.credential, &f.producer, &f.route, &effects)
        .await
        .unwrap();
    assert_eq!(
        withdrawn,
        vec!["whatsapp-egress:web_progress:p-1".to_owned()]
    );
    assert_eq!(f.state(&started[0]).await, "in_flight");
    for send in &partial {
        assert_eq!(f.state(send).await, "refused");
    }
    // Withdrawing again is a no-op.
    let again = f
        .handle
        .withdraw_whatsapp_outputs(&f.credential, &f.producer, &f.route, &effects)
        .await
        .unwrap();
    assert!(again.is_empty());
    assert_eq!(
        f.handle
            .withdraw_whatsapp_outputs(&f.credential, &f.producer, &f.route, &[String::new()])
            .await,
        Err(RuntimeStoreError::InvalidInput)
    );
}

#[tokio::test]
async fn withdrawal_and_first_attempt_exclude_each_other() {
    let f = Case::new().await;
    let sends = queue(&f, "heartbeat", "h-race", &["only"]).await;
    let effects = vec!["whatsapp-egress:heartbeat:h-race".to_owned()];
    let (withdrawn, attempt) = tokio::join!(
        f.handle
            .withdraw_whatsapp_outputs(&f.credential, &f.producer, &f.route, &effects),
        f.begin(&sends[0], None),
    );
    let withdrawn = withdrawn.unwrap();
    match attempt {
        Ok(_) => {
            assert!(withdrawn.is_empty());
            assert_eq!(f.state(&sends[0]).await, "in_flight");
        }
        Err(error) => {
            assert_eq!(error, RuntimeStoreError::Fenced);
            assert_eq!(withdrawn, effects);
            assert_eq!(f.state(&sends[0]).await, "refused");
        }
    }
    // A withdrawn output never starts afterwards.
    let later = queue(&f, "heartbeat", "h-late", &["late"]).await;
    let late = vec!["whatsapp-egress:heartbeat:h-late".to_owned()];
    f.handle
        .withdraw_whatsapp_outputs(&f.credential, &f.producer, &f.route, &late)
        .await
        .unwrap();
    assert!(matches!(
        f.begin(&later[0], None).await,
        Err(RuntimeStoreError::Fenced)
    ));
}

#[tokio::test]
async fn an_output_is_marked_once_every_part_of_it_is_settled() {
    use orkestr_v2_contracts::WhatsappMark;
    let named = "Not sent on WhatsApp: a.pdf (unavailable). It is in the Orkestr app.";
    let f = Case::new().await;
    for (identity, bodies, states) in [
        ("whole", vec!["a", "b"], vec!["accepted", "read"]),
        ("refused", vec!["a", "b"], vec!["refused", "refused"]),
        ("cut", vec!["a", "b"], vec!["delivered", "refused"]),
        ("named", vec![named], vec!["read"]),
        ("naming", vec!["a", named], vec!["read", "in_flight"]),
        (
            "unclear",
            vec!["a", "b"],
            vec!["terminal_unknown", "refused"],
        ),
        ("sending", vec!["a", "b"], vec!["in_flight", "refused"]),
        ("open", vec!["a", "b"], vec!["delivered", "queued"]),
        ("unknown", vec!["a"], vec!["terminal_unknown"]),
        ("long", vec!["a"], vec!["accepted"]),
        ("long#1", vec!["b"], vec!["queued"]),
    ] {
        let sends = queue(&f, "web_answer", identity, &bodies).await;
        for (send, state) in sends.iter().zip(states) {
            sqlx::query("UPDATE whatsapp_sends SET state=? WHERE send_id=?")
                .bind(state)
                .bind(send)
                .execute(&f.store.pool)
                .await
                .unwrap();
        }
    }
    let (owner, chat): (String, String) =
        sqlx::query_as("SELECT owner_id,conversation_id FROM whatsapp_sends LIMIT 1")
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
    let owner = orkestr_v2_contracts::OwnerId(Uuid::parse_str(&owner).unwrap());
    let chat = orkestr_v2_contracts::ConversationId(Uuid::parse_str(&chat).unwrap());
    f.store
        .save_session("synthetic-marks", &owner)
        .await
        .unwrap();
    let effect = |identity: &str| format!("whatsapp-egress:web_answer:{identity}");
    let asked = [
        "whole", "refused", "cut", "named", "naming", "unclear", "sending", "open", "unknown",
        "long", "missing",
    ]
    .map(effect);
    let marks = f
        .store
        .whatsapp_outcomes("synthetic-marks", &owner, &chat, &asked)
        .await
        .unwrap();
    assert_eq!(
        marks.into_iter().collect::<Vec<_>>(),
        vec![
            (effect("cut"), WhatsappMark::Partly),
            (effect("named"), WhatsappMark::Partly),
            (effect("refused"), WhatsappMark::NotSent),
            (effect("whole"), WhatsappMark::Sent),
        ]
    );
}
