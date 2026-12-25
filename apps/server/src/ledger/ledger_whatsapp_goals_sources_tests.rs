use super::*;

/// The adapter's goal command sequence, shared with its own contract tests.
const CONTRACT: &str =
    include_str!("../../../../tests/contracts/whatsapp/v1/adapter-core-routes.json");
const SOURCES: &str = "/ledger/whatsapp/goals/sources";

async fn register(case: &Case, session: &[String], body: &Value) -> (u16, Value) {
    send(
        &case.state,
        "POST",
        &case.path(SOURCES),
        &headers(session),
        &body.to_string(),
    )
    .await
}

fn registration(fields: Value) -> (String, Value) {
    let key = Uuid::new_v4().to_string();
    let mut body = fields;
    body["command_id"] = json!(key);
    (key, body)
}

fn with_source(registration: &Value, source: &Value) -> String {
    let mut body = registration.clone();
    body["source_message_id"] = source["message_id"].clone();
    body.to_string()
}

#[tokio::test]
async fn whatsapp_goal_sources_apply_the_adapter_goal_sequence() {
    let case = fixture::running(false).await;
    enroll(&case).await;
    let (_, _, session) = adapter(&case, &case.cookie).await;
    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    for step in contract["goal_commands"].as_array().unwrap() {
        let (key, body) = registration(step["source"].clone());
        let (status, source) = register(&case, &session, &body).await;
        assert_eq!(status, 201, "{step} {source}");
        assert!(
            source["message_id"]
                .as_str()
                .is_some_and(|id| Uuid::parse_str(id).is_ok_and(|id| !id.is_nil())),
            "{source}"
        );
        assert_eq!(
            register(&case, &session, &body).await,
            (200, source.clone())
        );
        let command = with_source(&body, &source);
        let (status, receipt) = post(&case, &session, &command).await;
        assert_eq!(status, 201, "{step} {receipt}");
        // What the adapter's goal receipt check requires.
        let n = &step["n"];
        assert_eq!(receipt["command_id"], json!(key));
        assert_eq!(receipt["kind"], "goal.set");
        assert_eq!(receipt["applied"], true);
        assert_eq!(receipt["duplicate"], false);
        assert_eq!((&receipt["n"], &receipt["goal"]["n"]), (n, n), "{receipt}");
        let (status, replay) = post(&case, &session, &command).await;
        assert_eq!(status, 200, "{replay}");
        assert_eq!(replay["duplicate"], true);
        assert_eq!(replay["goal"], receipt["goal"]);
    }
    let goals: Vec<Value> = read(&case, &session).await["goals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|goal| json!({"title": goal["title"], "status": goal["status"]}))
        .collect();
    assert_eq!(json!(goals), contract["goals_after"]);
    case.finish().await;
}

#[tokio::test]
async fn whatsapp_goal_sources_require_the_adapter_and_refuse_changed_or_foreign_proofs() {
    let case = fixture::running(false).await;
    let (_, _, session) = adapter(&case, &case.cookie).await;
    let human = browser(&case);
    let (key, done) = registration(json!({"kind": "done", "goal_n": 1, "fields": {}}));
    assert_error(
        send(
            &case.state,
            "POST",
            &case.path(SOURCES),
            &[],
            &done.to_string(),
        )
        .await,
        401,
        "unauthorized",
    );
    assert_error(
        register(&case, &human, &done).await,
        403,
        "adapter_required",
    );
    assert_error(
        register(&case, &session, &done).await,
        409,
        "ledger_not_enrolled",
    );
    enroll(&case).await;
    for invalid in [
        json!({"command_id": key, "source_message_id": key, "kind": "done", "goal_n": 1}),
        json!({"command_id": Uuid::nil(), "kind": "done", "goal_n": 1}),
        json!({"command_id": key, "kind": "add", "goal_n": null, "fields": {"title": "Only a title"}}),
    ] {
        assert_error(
            register(&case, &session, &invalid).await,
            400,
            "ledger_invalid",
        );
    }
    let unknown = format!("/api/v2/conversations/{}{SOURCES}", Uuid::new_v4());
    assert_error(
        send(
            &case.state,
            "POST",
            &unknown,
            &headers(&session),
            &done.to_string(),
        )
        .await,
        404,
        "ledger_not_found",
    );

    let (status, source) = register(&case, &session, &done).await;
    assert_eq!(status, 201, "{source}");
    let mut changed = done.clone();
    changed["kind"] = json!("pause");
    assert_error(
        register(&case, &session, &changed).await,
        409,
        "ledger_source_key_conflict",
    );
    // A second adapter credential can neither replay nor use the source.
    let (_, _, other) = adapter(&case, &case.cookie).await;
    assert_error(
        register(&case, &other, &done).await,
        403,
        "adapter_required",
    );
    assert_error(
        post(&case, &other, &with_source(&done, &source)).await,
        403,
        "adapter_required",
    );
    // The source proves exactly its registered command.
    let mut rekeyed = done.clone();
    rekeyed["command_id"] = json!(Uuid::new_v4());
    for mismatch in [&changed, &rekeyed] {
        assert_error(
            post(&case, &session, &with_source(mismatch, &source)).await,
            409,
            "ledger_source_not_goal_command",
        );
    }
    // The proof is valid; goal 1 does not exist yet.
    assert_error(
        post(&case, &session, &with_source(&done, &source)).await,
        409,
        "ledger_goal_number_unknown",
    );
    case.finish().await;
}
