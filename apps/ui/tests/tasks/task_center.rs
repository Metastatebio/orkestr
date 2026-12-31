use orkestr_v2_contracts::task_center::{TaskCenterState::*, TaskRow};
use orkestr_v2_ui::{
    route::Route,
    task_center::{requires_owner, Page, TaskFilters},
};
use serde_json::json;

#[test]
fn reminders_follow_required_question_state_not_the_goal_category() {
    use orkestr_v2_contracts::ledger::{NeedsYouRequest, RequestState};
    let mut item: NeedsYouRequest = serde_json::from_value(json!({
        "request": {
            "id": "00000000-0000-4000-8000-000000000001", "short_ref": "R-1",
            "conversation_id": "00000000-0000-4000-8000-00000000000a", "request_key": "scope-review",
            "kind": "choice", "question": "Approve the scope?", "after_answer": "Continue the work",
            "blocking": true, "state": "open", "revision": 1, "delivery": "web_only",
            "created_ms": 1, "updated_ms": 1, "expires_ms": 200
        },
        "goal_review": { "goal_id": "00000000-0000-4000-8000-000000000002" }
    })).unwrap();
    assert!(
        requires_owner(&item, 100),
        "required goal decisions remain visible"
    );
    item.request.blocking = false;
    assert!(
        !requires_owner(&item, 100),
        "a suggestion has no attention badge"
    );
    item.request.blocking = true;
    assert!(
        !requires_owner(&item, 200),
        "expired questions do not keep asking"
    );
    for state in [
        RequestState::ResponseReceived,
        RequestState::Satisfied,
        RequestState::Cancelled,
    ] {
        item.request.state = state;
        assert!(!requires_owner(&item, 100), "{state:?}");
    }
}

fn row(number: i64, state: orkestr_v2_contracts::task_center::TaskCenterState) -> TaskRow {
    serde_json::from_value(json!({
        "conversation": { "id": "00000000-0000-4000-8000-00000000000a" },
        "task_id": format!("00000000-0000-4000-8000-{number:012}"),
        "task_number": number,
        "state": state,
        "request_ids": [],
        "revision": 1,
    }))
    .unwrap()
}

#[test]
fn task_center_bookmarks_round_trip_status_and_thread_filters() {
    let filtered =
        "#ledger/all?status=ready_for_review&conversation=00000000-0000-4000-8000-00000000000a";
    for hash in ["#ledger", "#ledger/all", filtered] {
        let route = Route::parse(hash).unwrap();
        assert!(route.is_task_center());
        assert_eq!(route.hash(), hash);
    }
    let Some(Route::LedgerAll(filters)) = Route::parse(filtered) else {
        panic!("expected All tasks with filters");
    };
    assert_eq!(filters.status, Some(ReadyForReview));
    assert!(filters.conversation.is_some());
    assert_eq!(
        TaskFilters::from_query("conversation=bad&status=bad"),
        TaskFilters::default()
    );
}

#[test]
fn paging_retains_unique_rows_and_replaces_the_server_total_and_cursor() {
    let mut first = Page {
        goal_counts: None,
        rows: vec![row(1, NeedsYou), row(2, Working)],
        next_cursor: Some("page+2&fixture".into()),
        total: 10,
        truncated: true,
    };
    first.append(
        Page {
            goal_counts: None,
            rows: vec![row(2, Working), row(3, Unknown)],
            next_cursor: Some("next".into()),
            total: 9,
            truncated: true,
        },
        |row| row.task_id,
    );
    assert_eq!(
        first
            .rows
            .iter()
            .map(|row| row.task_number)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(first.total, 9);
    assert_eq!(first.next_cursor.as_deref(), Some("next"));
    first.append(
        Page {
            goal_counts: None,
            rows: vec![],
            next_cursor: Some("next".into()),
            total: 9,
            truncated: true,
        },
        |row| row.task_id,
    );
    assert!(first.next_cursor.is_none());
    assert!(first.truncated);
}
