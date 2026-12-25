//! A scripted [`CoreView`] for differential tests.
//!
//! A script maps a canonical request key to what Core answered: one response
//! (`{"status": n, "body": …}`) served every time, or a list served in order
//! whose last entry repeats. The key is the method, the route path and the
//! query parameters sorted by name, then the JSON body with sorted keys for
//! a write (`POST /timer-outcomes {"claim_id":…,"text":…}`); a write
//! scripted as `<method> <path> *` answers any body. The journal is
//! scripted whole under [`JOURNAL`]: an events read returns the journal's
//! events after the cursor, as Core would. Generators record the same keys
//! from the pinned adapter's stub client, so a Rust observer driven by the
//! script sees exactly the documents the adapter saw.

use super::view::{CoreView, GoalFooter, ViewError, ViewResult};
use orkestr_v2_store_sqlite::whatsapp_egress::{AnswersSince, HostResult};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

/// The script key holding the whole journal (a list of envelopes).
pub const JOURNAL: &str = "__journal__";

/// One scripted response: a status and an optional body.
#[derive(Clone, Debug, PartialEq)]
pub struct Scripted {
    pub status: u16,
    pub body: Value,
}

/// The canonical request key (see the module documentation).
pub fn key(method: &str, path: &str, query: &[(&str, String)], body: Option<&Value>) -> String {
    let mut query: Vec<(&str, &String)> = query.iter().map(|(k, v)| (*k, v)).collect();
    query.sort();
    let mut key = format!("{method} {path}");
    if !query.is_empty() {
        let joined: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
        key.push('?');
        key.push_str(&joined.join("&"));
    }
    if let Some(body) = body {
        key.push(' ');
        key.push_str(&canonical(body));
    }
    key
}

/// JSON with object keys sorted, no spaces, non-ASCII kept (Python's
/// `json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=False)`).
pub fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let items: Vec<String> = sorted
                .iter()
                .map(|(k, v)| format!("{}:{}", Value::String((*k).clone()), canonical(v)))
                .collect();
            format!("{{{}}}", items.join(","))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", items.join(","))
        }
        other => other.to_string(),
    }
}

/// Responses keyed by request; every request is logged.
#[derive(Debug, Default)]
pub struct ReplayView {
    responses: Mutex<BTreeMap<String, VecDeque<Scripted>>>,
    journal: Vec<Value>,
    log: Mutex<Vec<String>>,
}

fn scripted(item: &Value) -> Scripted {
    Scripted {
        status: item
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(200),
        body: item.get("body").cloned().unwrap_or(Value::Null),
    }
}

impl ReplayView {
    /// Load `{"<key>": response | [response, …], "__journal__": [event, …]}`.
    pub fn from_script(script: &Value) -> Self {
        let mut responses = BTreeMap::new();
        let mut journal = Vec::new();
        if let Some(map) = script.as_object() {
            for (key, entry) in map {
                if key == JOURNAL {
                    journal = entry.as_array().cloned().unwrap_or_default();
                    continue;
                }
                let queue: VecDeque<Scripted> = match entry {
                    Value::Array(items) => items.iter().map(scripted).collect(),
                    item => VecDeque::from([scripted(item)]),
                };
                responses.insert(key.clone(), queue);
            }
        }
        Self {
            responses: Mutex::new(responses),
            journal,
            log: Mutex::new(Vec::new()),
        }
    }

    /// Add one response for `key`.
    pub fn push(&self, key: String, status: u16, body: Value) {
        self.responses
            .lock()
            .expect("replay responses")
            .entry(key)
            .or_default()
            .push_back(Scripted { status, body });
    }

    /// Every request made, in order.
    pub fn log(&self) -> Vec<String> {
        self.log.lock().expect("replay log").clone()
    }

    fn take(&self, key: String) -> ViewResult<Scripted> {
        self.log.lock().expect("replay log").push(key.clone());
        let mut responses = self.responses.lock().expect("replay responses");
        // A write's body follows the path's first space after the method.
        let any = key
            .match_indices(' ')
            .nth(1)
            .map(|(at, _)| format!("{} *", &key[..at]));
        let found = if responses.get(&key).is_some_and(|q| !q.is_empty()) {
            Some(key.clone())
        } else {
            any.filter(|any| responses.get(any).is_some_and(|q| !q.is_empty()))
        };
        let queue = found
            .and_then(|found| responses.get_mut(&found))
            .ok_or_else(|| ViewError::unavailable(&format!("unscripted:{key}")))?;
        // The last scripted response keeps answering.
        Ok(if queue.len() > 1 {
            queue.pop_front().expect("nonempty queue")
        } else {
            queue[0].clone()
        })
    }

    pub(super) fn ok(&self, key: String) -> ViewResult<Value> {
        let response = self.take(key)?;
        match response.status {
            200 => Ok(response.body),
            status => Err(ViewError::status(status, "scripted")),
        }
    }

    fn optional(&self, key: String, absent: u16) -> ViewResult<Option<Value>> {
        let response = self.take(key)?;
        match response.status {
            200 => Ok(Some(response.body)),
            status if status == absent => Ok(None),
            status => Err(ViewError::status(status, "scripted")),
        }
    }
}

impl CoreView for ReplayView {
    async fn whatsapp_inputs(&self, after_sequence: i64, limit: u16) -> ViewResult<Value> {
        let query = [
            ("after_sequence", after_sequence.to_string()),
            ("limit", limit.to_string()),
        ];
        self.ok(key("GET", "/whatsapp-inputs", &query, None))
    }

    /// Empty unless scripted.
    async fn host_results(&self, _: AnswersSince) -> ViewResult<Vec<HostResult>> {
        let key = "GET /host-results";
        if !self.responses.lock().unwrap().contains_key(key) {
            return Ok(Vec::new());
        }
        let found = self.ok(key.to_owned())?;
        Ok(found
            .as_array()
            .into_iter()
            .flatten()
            .map(|result| HostResult {
                message_id: result["message_id"].as_str().unwrap_or_default().to_owned(),
                admitted_ms: result["admitted_ms"].as_i64().unwrap_or_default(),
            })
            .collect())
    }

    async fn execution(&self, run_id: &str, fast: bool) -> ViewResult<Option<Value>> {
        let path = if fast {
            "/fast/execution"
        } else {
            "/execution"
        };
        self.optional(
            key("GET", path, &[("run_id", run_id.to_owned())], None),
            404,
        )
    }

    async fn accepted_results(&self, after_sequence: i64, limit: u16) -> ViewResult<Value> {
        let query = [
            ("after_sequence", after_sequence.to_string()),
            ("limit", limit.to_string()),
        ];
        self.ok(key("GET", "/accepted-results", &query, None))
    }

    async fn payload(&self, payload_id: &str) -> ViewResult<Value> {
        self.ok(key("GET", &format!("/payloads/{payload_id}"), &[], None))
    }

    async fn events(&self, after: i64, limit: u16) -> ViewResult<Vec<Value>> {
        let query = [("after", after.to_string()), ("limit", limit.to_string())];
        let request = key("GET", "/events", &query, None);
        if self
            .responses
            .lock()
            .expect("replay responses")
            .contains_key(&request)
        {
            let body = self.ok(request)?;
            return Ok(body.as_array().cloned().unwrap_or_default());
        }
        self.log.lock().expect("replay log").push(request);
        Ok(self
            .journal
            .iter()
            .filter(|event| event.get("sequence").and_then(Value::as_i64) > Some(after))
            .take(usize::from(limit))
            .cloned()
            .collect())
    }

    async fn window(&self) -> ViewResult<Option<Value>> {
        self.optional(key("GET", "/window", &[], None), 204)
    }

    async fn timer_inputs(
        &self,
        after_sequence: i64,
        limit: u16,
        include_ledger: bool,
    ) -> ViewResult<Value> {
        let mut query = vec![
            ("after_sequence", after_sequence.to_string()),
            ("limit", limit.to_string()),
        ];
        if include_ledger {
            query.push(("include", "ledger".to_owned()));
        }
        self.ok(key("GET", "/timer-inputs", &query, None))
    }

    async fn timer_outcome(&self, claim_id: &str, text: &str) -> ViewResult<Value> {
        let body = serde_json::json!({"claim_id": claim_id, "text": text});
        self.ok(key("POST", "/timer-outcomes", &[], Some(&body)))
    }

    async fn thread_ask_inputs(&self, after_sequence: i64, limit: u16) -> ViewResult<Value> {
        let query = [
            ("after_sequence", after_sequence.to_string()),
            ("limit", limit.to_string()),
        ];
        self.ok(key("GET", "/thread-ask-inputs", &query, None))
    }

    async fn snapshot(&self, after: Option<i64>, limit: u16) -> ViewResult<Value> {
        let query = match after {
            Some(after) => vec![("after", after.to_string()), ("limit", limit.to_string())],
            None => Vec::new(),
        };
        self.ok(key("GET", "", &query, None))
    }

    async fn render_reply(&self, text: &str) -> ViewResult<Value> {
        let body = serde_json::json!({ "text": text });
        self.ok(key("POST", "/settings/render", &[], Some(&body)))
    }

    async fn whatsapp_footer(&self, text: &str) -> ViewResult<Value> {
        let body = serde_json::json!({ "text": text });
        self.ok(key("POST", "/ledger/whatsapp-footer", &[], Some(&body)))
    }

    async fn goal_footer(&self) -> ViewResult<GoalFooter> {
        let body = self.ok(key("GET", "/goal-footer", &[], None))?;
        Ok(GoalFooter {
            override_setting: body.get("override").and_then(Value::as_bool),
            line: body.get("line").and_then(Value::as_str).map(str::to_owned),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_sort_query_and_body() {
        assert_eq!(
            key(
                "GET",
                "/accepted-results",
                &[("limit", "50".into()), ("after_sequence", "3".into())],
                None
            ),
            "GET /accepted-results?after_sequence=3&limit=50"
        );
        assert_eq!(
            key(
                "POST",
                "/settings/render",
                &[],
                Some(&json!({"text": "Grüße \"x\""}))
            ),
            "POST /settings/render {\"text\":\"Grüße \\\"x\\\"\"}"
        );
    }

    #[tokio::test]
    async fn replay_answers_in_order_and_logs() {
        let view = ReplayView::from_script(&json!({
            "GET /window": [{"status": 204}, {"status": 200, "body": {"state": "closed"}}],
            "__journal__": [{"sequence": 3}, {"sequence": 5}, {"sequence": 9}],
        }));
        assert_eq!(view.window().await.unwrap(), None);
        assert_eq!(
            view.window().await.unwrap(),
            Some(json!({"state": "closed"}))
        );
        assert_eq!(
            view.window().await.unwrap(),
            Some(json!({"state": "closed"}))
        );
        assert!(view.payload("x").await.is_err());
        assert_eq!(
            view.events(3, 1).await.unwrap(),
            vec![json!({"sequence": 5})]
        );
        assert_eq!(view.log().len(), 5);
    }
}
