use crate::transport::{self, Failure};
use orkestr_v2_contracts::task_center::{
    TaskCenterSnapshot, TaskListPage, TaskListQuery, ThreadListPage, ThreadListQuery,
};
use orkestr_v2_ui::task_center::{Page, TaskFilters};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::fmt::Write;

pub const COUNTERS_PATH: &str = "/api/v2/task-center/counters";

pub trait TaskCenterRead {
    async fn counters(&self) -> Result<TaskCenterSnapshot, Failure>;
    async fn tasks(&self, query: TaskListQuery) -> Result<TaskListPage, Failure>;
    async fn threads(&self, query: ThreadListQuery) -> Result<ThreadListPage, Failure>;
}

#[derive(Clone, Copy)]
pub struct BrowserTaskCenter;

impl TaskCenterRead for BrowserTaskCenter {
    async fn counters(&self) -> Result<TaskCenterSnapshot, Failure> {
        get(COUNTERS_PATH).await
    }

    async fn tasks(&self, query: TaskListQuery) -> Result<TaskListPage, Failure> {
        let filters = TaskFilters {
            status: query.status,
            conversation: query.conversation,
        };
        get(&page_path(
            "tasks",
            filters.query(),
            query.cursor.as_deref(),
            query.limit,
        ))
        .await
    }

    async fn threads(&self, query: ThreadListQuery) -> Result<ThreadListPage, Failure> {
        use orkestr_v2_contracts::task_center::GoalThreadFilter;
        let mut filters = Vec::new();
        if query.without_goals == Some(true) {
            filters.push("without_goals=true".into());
        }
        if let Some(goals) = query.goals {
            let mode = match goals {
                GoalThreadFilter::All => "all",
                GoalThreadFilter::WithGoals => "with_goals",
                GoalThreadFilter::DecisionNeeded => "decision_needed",
                GoalThreadFilter::NoGoalYet => "no_goal_yet",
            };
            filters.push(format!("goals={mode}"));
        }
        if let Some(search) = query.search {
            filters.push(format!("search={}", escaped(&search)));
        }
        get(&page_path(
            "threads",
            filters.join("&"),
            query.cursor.as_deref(),
            query.limit,
        ))
        .await
    }
}

pub async fn get<T: DeserializeOwned>(path: &str) -> Result<T, Failure> {
    transport::request("GET", path, Value::Null, "", "").await
}

pub(crate) fn escaped(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn page_path(route: &str, filters: String, cursor: Option<&str>, limit: Option<u32>) -> String {
    let mut path = format!("/api/v2/task-center/{route}");
    let query: Vec<_> = [
        (!filters.is_empty()).then_some(filters),
        cursor.map(|cursor| format!("cursor={}", escaped(cursor))),
        limit.map(|limit| format!("limit={limit}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !query.is_empty() {
        path.push('?');
        path.push_str(&query.join("&"));
    }
    path
}

pub async fn tasks(
    client: &impl TaskCenterRead,
    conversation: orkestr_v2_contracts::ConversationId,
    cursor: Option<String>,
) -> Result<Page<orkestr_v2_contracts::task_center::TaskRow>, Failure> {
    let page = client
        .tasks(TaskListQuery {
            conversation: Some(conversation),
            cursor,
            limit: Some(100),
            ..Default::default()
        })
        .await?;
    Ok(Page {
        goal_counts: None,
        rows: page.rows,
        next_cursor: page.next_cursor,
        total: page.total,
        truncated: page.truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_text_and_opaque_cursors_are_escaped() {
        assert_eq!(page_path("threads", format!("goals=all&search={}", escaped("sample + α&")),
            Some("old+cursor&value"), Some(100)),
            "/api/v2/task-center/threads?goals=all&search=sample%20%2B%20%CE%B1%26&cursor=old%2Bcursor%26value&limit=100");
    }
}
