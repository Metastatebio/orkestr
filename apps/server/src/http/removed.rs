//! API paths of functions Orkestr no longer has. A page that was loaded before
//! an update may still ask for them; it shows this sentence.
use crate::Error;
use axum::http::StatusCode;

/// The answer for an API path no route serves.
pub(crate) fn unknown_endpoint(path: &str) -> Error {
    if removed(path) {
        return Error(
            StatusCode::GONE,
            "feature_removed",
            "Orkestr no longer has this function. Reload the page.",
        );
    }
    Error(StatusCode::NOT_FOUND, "not_found", "Endpoint not found")
}

fn removed(path: &str) -> bool {
    let Some(path) = path.strip_prefix("/api/v2/") else {
        return false;
    };
    let parts: Vec<&str> = path.split('/').collect();
    matches!(
        parts.as_slice(),
        ["memory", ..]
            | ["thread-ask-grants"]
            | [
                "conversations",
                _,
                "thread-ask-grant"
                    | "thread-asks"
                    | "thread-ask-inputs"
                    | "restricted"
                    | "tracker"
                    | "workers"
                    | "worker-tasks",
                ..
            ]
            | ["conversations", _, "messages", _, "revisions"]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_of_removed_functions_say_so() {
        for path in [
            "/api/v2/memory/settings",
            "/api/v2/conversations/a/messages/b/revisions",
            "/api/v2/conversations/a/thread-asks/targets",
            "/api/v2/conversations/a/restricted/approvals",
            "/api/v2/thread-ask-grants",
            "/api/v2/conversations/a/tracker",
            "/api/v2/conversations/a/tracker/automation",
            "/api/v2/conversations/a/workers",
            "/api/v2/conversations/a/worker-tasks",
            "/api/v2/conversations/a/worker-tasks/b/hold",
            "/api/v2/conversations/a/worker-tasks/b/payload",
        ] {
            assert_eq!(unknown_endpoint(path).0, StatusCode::GONE, "{path}");
        }
        for path in [
            "/api/v2/missing",
            "/api/v2/memoryless",
            "/api/v2/conversations/a/files",
            "/api/v2/conversations/a/messages/b",
            "/api/v2/conversations/a/messages/b/revisions/c",
            "/api/v2/conversations/a/revisions",
            "/api/v2/conversations/a/trackers",
            "/memory",
        ] {
            assert_eq!(unknown_endpoint(path).0, StatusCode::NOT_FOUND, "{path}");
        }
    }
}
