use super::*;
use serde_json::Value;
use std::sync::Mutex as StdMutex;

/// A synthetic host desk service.
#[derive(Default)]
pub(crate) struct FakeHost {
    pub(crate) desks: Vec<Value>,
    /// Requests other than `list`, as `verb slug`.
    pub(crate) actions: Vec<String>,
    pub(crate) lists: usize,
    /// The answer to the next actions; by default the desk takes the state the verb implies.
    pub(crate) answer: Option<Value>,
    /// Closes every connection without an answer.
    pub(crate) down: bool,
}
impl FakeHost {
    pub(crate) fn desk(mut self, slug: &str, state: &str, port: u16) -> Self {
        self.desks
            .push(json!({"slug": slug, "label": format!("Desk {slug}"), "state": state, "web_port": port}));
        self
    }
    fn reply(&mut self, request: &Value) -> Value {
        let (verb, slug) = (request["verb"].as_str().unwrap(), &request["slug"]);
        if verb == "list" {
            self.lists += 1;
            return json!({"ok": true, "desks": self.desks});
        }
        self.actions
            .push(format!("{verb} {}", slug.as_str().unwrap()));
        if let Some(answer) = &self.answer {
            return answer.clone();
        }
        let after = if verb == "stop" { "inactive" } else { "active" };
        match self.desks.iter_mut().find(|desk| desk["slug"] == *slug) {
            Some(desk) => {
                desk["state"] = json!(after);
                json!({"ok": true, "state": after})
            }
            None => json!({"ok": false, "error": "unknown_desk"}),
        }
    }
}

/// Serves `host` on a new socket and returns the server's client of it.
pub(crate) async fn serve(host: FakeHost) -> (Arc<StdMutex<FakeHost>>, Arc<DesktopHost>) {
    let path = std::env::temp_dir().join(format!("desks-{}.sock", Uuid::new_v4().simple()));
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let host = Arc::new(StdMutex::new(host));
    let served = host.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = tokio::io::BufReader::new(socket);
            let mut line = String::new();
            let _ = tokio::io::AsyncBufReadExt::read_line(&mut socket, &mut line).await;
            let reply = {
                let mut host = served.lock().unwrap();
                if host.down {
                    continue;
                }
                host.reply(&serde_json::from_str(&line).unwrap())
            };
            let _ = socket
                .get_mut()
                .write_all(reply.to_string().as_bytes())
                .await;
        }
    });
    (host, Arc::new(DesktopHost::new(path)))
}

fn code<T>(result: Result<T, Error>) -> &'static str {
    result.err().map_or("ok", |error| error.1)
}

#[tokio::test]
async fn a_list_is_shared_while_recent_and_read_again_after_an_action() {
    let (host, client) = serve(FakeHost::default().desk("a", "inactive", 16001)).await;
    let minute = Duration::from_secs(60);
    assert_eq!(
        client.desk("a", minute).await.ok().unwrap().web_port,
        Some(16001)
    );
    assert_eq!(code(client.desk("b", minute).await), "desktop_not_found");
    assert_eq!(host.lock().unwrap().lists, 1);
    assert_eq!(client.act("a", Verb::Start).await.ok().unwrap(), "active");
    assert_eq!(client.desk("a", minute).await.ok().unwrap().state, "active");
    assert_eq!(host.lock().unwrap().lists, 2);
    assert_eq!(host.lock().unwrap().actions, ["start a"]);
}

#[tokio::test]
async fn a_silent_service_keeps_a_recent_list_and_leaves_an_action_unknown() {
    let (host, client) = serve(FakeHost::default().desk("a", "active", 16001)).await;
    host.lock().unwrap().down = true;
    assert_eq!(
        code(client.desks(Duration::ZERO).await),
        "desktop_inventory_unavailable"
    );
    host.lock().unwrap().down = false;
    assert!(client.desks(Duration::ZERO).await.is_ok());
    host.lock().unwrap().down = true;
    assert!(client.desks(Duration::ZERO).await.is_ok());
    assert_eq!(
        code(client.act("a", Verb::Stop).await),
        "desktop_action_unknown"
    );
    // The action dropped the list, so nothing older is shown as current.
    assert_eq!(
        code(client.desks(Duration::from_secs(60)).await),
        "desktop_inventory_unavailable"
    );
}

#[tokio::test]
async fn refusals_and_invalid_lists_are_refused() {
    let (host, client) = serve(FakeHost::default().desk("a", "active", 16001)).await;
    for (answer, expected) in [
        (
            json!({"ok": false, "error": "not_allowed"}),
            "desktop_action_denied",
        ),
        (
            json!({"ok": false, "error": "unknown_desk"}),
            "desktop_not_found",
        ),
        (
            json!({"ok": false, "error": "failed"}),
            "desktop_action_failed",
        ),
    ] {
        host.lock().unwrap().answer = Some(answer);
        assert_eq!(code(client.act("a", Verb::Stop).await), expected);
    }
    for (slug, port) in [("../bad", 16001), ("a", 80), ("a", 0)] {
        let (_, client) = serve(FakeHost::default().desk(slug, "active", port)).await;
        assert_eq!(
            code(client.desks(Duration::ZERO).await),
            "desktop_inventory_unavailable",
            "{slug}:{port}"
        );
    }
    let twice = FakeHost::default()
        .desk("a", "active", 16001)
        .desk("a", "active", 16002);
    let (_, client) = serve(twice).await;
    assert!(client.desks(Duration::ZERO).await.is_err());
}
