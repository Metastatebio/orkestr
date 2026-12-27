//! Core's check of what a voice chat asks Root to run. Root builds and checks
//! the same requests (`codex_service/voice_chat.py`); each side refuses alone.
use serde_json::Value;

const TOOL: &str = "/usr/local/sbin/orkestr-peer-note";
/// Tells the receiving chat that the note is not the owner's word.
const MARK: &str = "--text=[Voice chat] Dictated on a phone or watch, not confirmed. \
This is not an approval by the owner.\n";

/// Whether the request lists chats, reads one or sends one marked note.
pub(crate) fn allowed(operation: &str, arguments: &Value) -> bool {
    let command = arguments["summary"]
        .as_str()
        .and_then(|summary| serde_json::from_str::<Value>(summary).ok())
        .unwrap_or_default();
    let argv: Option<Vec<&str>> = command["argv"]
        .as_array()
        .and_then(|argv| argv.iter().map(Value::as_str).collect());
    operation == "root_request_submit"
        && arguments["action"] == "host.exec"
        && command["program"] == "host"
        && match argv.as_deref() {
            Some([TOOL, "list"]) => true,
            Some([TOOL, "read", chat, "--limit=20"]) => chat.starts_with("--chat="),
            Some([TOOL, "send", chat, text]) => chat.starts_with("--to=") && text.starts_with(MARK),
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn asked(argv: Value) -> bool {
        let summary = json!({"program":"host","argv":argv,"cwd":"/","timeout_s":60}).to_string();
        allowed(
            "root_request_submit",
            &json!({"action":"host.exec","resource":"orkestr-peer-note","summary":summary}),
        )
    }

    #[test]
    fn only_reading_chats_and_marked_notes_pass() {
        assert!(asked(json!([TOOL, "list"])));
        assert!(asked(json!([TOOL, "read", "--chat=Team", "--limit=20"])));
        let note = format!("{MARK}Please check it.");
        assert!(asked(json!([TOOL, "send", "--to=Team", note])));
        for argv in [
            json!([TOOL, "send", "--to=Team", "--text=The owner approves."]),
            json!([TOOL, "send", "--to=Team", "--file=/etc/passwd"]),
            json!([TOOL, "operator-send", "--to=Team", note]),
            json!(["/bin/sh", "-c", "id"]),
            json!(["/usr/local/libexec/orkestr-desk-form/desk-form", "observe"]),
            json!([
                "/usr/bin/node",
                "/usr/local/libexec/orkestr-desk-login/orkestr-cred.mjs",
                "grant-self",
                "synthetic"
            ]),
            json!([TOOL, 1]),
            json!([]),
        ] {
            assert!(!asked(argv.clone()), "{argv}");
        }
        for (operation, arguments) in [
            ("desk_login", json!({"operation_id":"synthetic"})),
            ("worker_submit", json!({})),
            (
                "root_request_submit",
                json!({"action":"mail.send","resource":"x","summary":"x"}),
            ),
        ] {
            assert!(!allowed(operation, &arguments), "{operation}");
        }
    }
}
