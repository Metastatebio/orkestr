use crate::production_runtime::tests as fixtures;

#[tokio::test]
async fn window_eligibility_ignores_old_unadmitted_inputs_without_spending_resume_setup() {
    let f = fixtures::setup().await;
    let _binding = fixtures::ready(&f).await;
    let browser = super::tests::browser(&f).await;
    let _old = super::tests::input(&f, "unadmitted-old").await;
    let request = super::tests::input(&f, "window-input").await;
    let admitted = f
        .store
        .admit_execution_window_authenticated(&browser, &f.conversation, &request)
        .await
        .unwrap();
    let grant = f
        .handle
        .issue_execution_window_credential(
            &f.token,
            admitted.status.window_id,
            1,
            "synthetic-boot",
            admitted.status.expires_at_ms,
            &"a".repeat(64),
        )
        .await
        .unwrap();
    let bound = f
        .handle
        .bind_execution_window(&f.token, &grant)
        .await
        .unwrap();
    // Successor setup checks eligibility while its own window is still opening.
    assert!(
        bound
            .held_owner_inputs_authenticated(grant.credential(), &f.conversation, 0, 1)
            .await
            .unwrap()
            .eligible_input_available
    );
    bound
        .activate_execution_window(
            grant.credential(),
            admitted.status.window_id,
            1,
            "synthetic-boot",
        )
        .await
        .unwrap();
    // Simulate the committed consumption of the admitted turn. Old input is
    // still queued and visible to the browser, but cannot be claimed here.
    sqlx::query("UPDATE reasoning_inbox SET state='consumed' WHERE event_id=?")
        .bind(request.input_event_id.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
    assert!(
        f.store
            .held_owner_inputs_for_browser(&browser, &f.conversation, 0, 1)
            .await
            .unwrap()
            .eligible_input_available
    );
    assert!(
        !bound
            .held_owner_inputs_authenticated(grant.credential(), &f.conversation, 0, 1)
            .await
            .unwrap()
            .eligible_input_available
    );
    let mut follow = super::tests::input(&f, "fresh-follow-up").await;
    assert!(
        !bound
            .held_owner_inputs_authenticated(grant.credential(), &f.conversation, 0, 1)
            .await
            .unwrap()
            .eligible_input_available
    );
    follow.expected_generation = 1;
    follow.window_id = Some(admitted.status.window_id);
    f.store
        .admit_execution_window_authenticated(&browser, &f.conversation, &follow)
        .await
        .unwrap();
    assert!(
        bound
            .held_owner_inputs_authenticated(grant.credential(), &f.conversation, 0, 1)
            .await
            .unwrap()
            .eligible_input_available
    );
    let setups: i64 = sqlx::query_scalar("SELECT count(*) FROM production_resume_metadata")
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(setups, 0);
}

/// A window closes canonically only after a turn of its first input, so the
/// owner passes the other automatic inputs of a window but never that one.
#[tokio::test]
async fn the_owner_passes_a_joined_note_but_not_the_one_that_opened_the_window() {
    let f = fixtures::setup().await;
    let browser = super::tests::browser(&f).await;
    let opener = super::tests::input(&f, "opening-note").await;
    let window = f
        .store
        .admit_execution_window_authenticated(&browser, &f.conversation, &opener)
        .await
        .unwrap()
        .status
        .window_id;
    let mut inputs = vec![opener];
    for (key, author) in [("joined-note", "v1_agent"), ("question", "owner")] {
        let mut input = super::tests::input(&f, key).await;
        sqlx::query("INSERT INTO message_authors(message_id,author) VALUES(?,?)")
            .bind(input.input_message_id.to_string())
            .bind(author)
            .execute(&f.store.pool)
            .await
            .unwrap();
        input.expected_generation = 1;
        input.window_id = Some(window);
        sqlx::query("INSERT INTO execution_window_inputs(owner_id,conversation_id,request_key,semantic_digest,window_id,message_id,event_id,input_request_key,receipt_json) SELECT owner_id,conversation_id,?,semantic_digest,window_id,?,?,?,receipt_json FROM execution_window_inputs WHERE window_id=? LIMIT 1")
            .bind(&input.request_key)
            .bind(input.input_message_id.to_string())
            .bind(input.input_event_id.to_string())
            .bind(&input.input_request_key)
            .bind(window.to_string())
            .execute(&f.store.pool)
            .await
            .unwrap();
        inputs.push(input);
    }
    sqlx::query("INSERT INTO message_authors(message_id,author) VALUES(?,'v1_agent')")
        .bind(inputs[0].input_message_id.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
    let conversation = f.conversation.to_string();
    let window = window.to_string();
    let queue = crate::runtime::inbox_order::Queue {
        conversation: &conversation,
        window: Some(&window),
        slot_claimant: None,
    };
    let mut connection = f.store.pool.acquire().await.unwrap();
    for taken in [0, 2, 1] {
        let next = queue.next(&mut connection).await.unwrap().unwrap();
        let event: String = sqlx::query_scalar(
            "SELECT event_id FROM reasoning_inbox WHERE conversation_id=? AND sequence=?",
        )
        .bind(&conversation)
        .bind(next)
        .fetch_one(&mut *connection)
        .await
        .unwrap();
        assert_eq!(event, inputs[taken].input_event_id.to_string());
        sqlx::query("UPDATE reasoning_inbox SET state='consumed' WHERE event_id=?")
            .bind(&event)
            .execute(&mut *connection)
            .await
            .unwrap();
    }
}
