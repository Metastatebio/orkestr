//! Core desk authority behind the host's per-desk switch: leases Core issues itself, the view
//! proxy over HTTP and WebSocket, and their behaviour while the switch moves.
use super::*;
use crate::conversation_resources_http::tests::{case, send, Case};
use crate::desktop_authority::tests::write;
use crate::desktop_http::tests::{fake_v1, FakeV1, V1_TOKEN};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc as StdArc, Mutex as StdMutex};

const HOST: &str = "127.0.0.1:19882";
const ORIGIN: &str = "http://127.0.0.1:19882";
const PROBE: &str = "probe";
const OTHER: &str = "probe-2";

/// A synthetic desk: its web client page over HTTP/1.0 and an echoing WebSocket.
struct FakeDesk {
    port: u16,
    heads: StdArc<StdMutex<Vec<String>>>,
}
async fn fake_desk() -> FakeDesk {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let heads = StdArc::new(StdMutex::new(Vec::new()));
    let seen = heads.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buffer = [0_u8; 4096];
                let end = loop {
                    let Ok(n) = socket.read(&mut buffer).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buffer[..n]);
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..end]).to_string();
                seen.lock().unwrap().push(head.clone());
                if head.to_ascii_lowercase().contains("upgrade: websocket") {
                    let reply = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: synthetic-accept\r\n\r\n";
                    if socket.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                    loop {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if socket.write_all(&buffer[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
                let body = "<html>synthetic desk client</html>";
                let reply = format!(
                    "HTTP/1.0 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nSet-Cookie: desk=never-forwarded\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    FakeDesk { port, heads }
}

struct Chat {
    id: ConversationId,
    grant: String,
}
impl Chat {
    fn path(&self, rest: &str) -> String {
        format!("/api/v2/conversations/{}{rest}", self.id)
    }
    fn grant(&self) -> String {
        format!("{DESKTOP_GRANT_HEADER}: {}", self.grant)
    }
    fn view(&self, token: &str) -> [String; 3] {
        [
            self.grant(),
            format!("{CONVERSATION_HEADER}: {}", self.id),
            format!("{FENCING_HEADER}: {token}"),
        ]
    }
}

struct Fixture {
    case: Case,
    addr: SocketAddr,
    desk: FakeDesk,
    other_desk: FakeDesk,
    routing: PathBuf,
    revision: i64,
    a: Chat,
    b: Chat,
}
impl Fixture {
    /// Rewrites the routing file at the next revision.
    fn route(&mut self, mode: &str, core: &[&str], idle_release_ms: Option<i64>) {
        self.revision += 1;
        let desks = json!({
            PROBE: {"web_port": self.desk.port, "core": core.contains(&PROBE)},
            OTHER: {"web_port": self.other_desk.port, "core": core.contains(&OTHER)},
        });
        let mut body = json!({"schema_version":1,"revision":self.revision,
            "core_authority":mode,"desks":desks});
        if let Some(ms) = idle_release_ms {
            body["idle_release_ms"] = json!(ms);
        }
        write(&self.routing, &body);
    }
    async fn acquire(&self, chat: &Chat, slug: &str) -> (u16, Value) {
        send(
            &self.case.state,
            "POST",
            &chat.path(&format!("/desktops/{slug}/acquire")),
            &[&chat.grant()],
            r#"{"ttl_ms":600000,"purpose":"synthetic probe"}"#,
        )
        .await
    }
    async fn heartbeat(&self, chat: &Chat, slug: &str, token: &str) -> (u16, Value) {
        send(
            &self.case.state,
            "POST",
            &chat.path(&format!("/desktops/{slug}/heartbeat")),
            &[&chat.grant()],
            &json!({"fencing_token": token}).to_string(),
        )
        .await
    }
    async fn release(&self, chat: &Chat, slug: &str, token: &str) -> (u16, Value) {
        send(
            &self.case.state,
            "POST",
            &chat.path(&format!("/desktops/{slug}/release")),
            &[&chat.grant()],
            &json!({"fencing_token": token}).to_string(),
        )
        .await
    }
    async fn leases(&self, chat: &Chat) -> Vec<Value> {
        let (status, value) = send(
            &self.case.state,
            "GET",
            &chat.path("/desktops"),
            &[&chat.grant()],
            "",
        )
        .await;
        assert_eq!(status, 200, "{value}");
        value["leases"].as_array().unwrap().clone()
    }
    /// Lets the desk's reservations (the usual grace after a step) end now.
    async fn end_reservations(&self) {
        let pool = sqlx::SqlitePool::connect(&format!(
            "sqlite://{}",
            self.case.root.join("core.sqlite3").display()
        ))
        .await
        .unwrap();
        sqlx::query("UPDATE desktop_reservations SET since_ms=1,until_ms=2,reserved_until_ms=NULL")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }
    async fn expire_active_leases(&self) {
        let pool = sqlx::SqlitePool::connect(&format!(
            "sqlite://{}",
            self.case.root.join("core.sqlite3").display()
        ))
        .await
        .unwrap();
        sqlx::query("UPDATE desktop_leases SET expires_at_ms=1 WHERE state='active'")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }
    fn desk_requests(&self) -> usize {
        self.desk.heads.lock().unwrap().len()
    }
}

async fn chat(c: &Case, name: &str, thread: &str) -> Chat {
    chat_bound(c, name, thread, &[PROBE, OTHER]).await
}

async fn chat_bound(c: &Case, name: &str, thread: &str, slugs: &[&str]) -> Chat {
    let id = c
        .state
        .store
        .create_conversation_authenticated(
            &c.bearer,
            &ConversationInput {
                client_request_id: format!("desk-core-{name}"),
                name: name.into(),
            },
        )
        .await
        .unwrap()
        .0
        .conversation_id;
    let path = format!("/api/v2/conversations/{id}");
    let auth = c.auth();
    let bind = json!({"expected_revision": 0, "v1_thread_id": thread, "desktop_slugs": slugs});
    let (status, value) = send(
        &c.state,
        "PUT",
        &format!("{path}/desktop-binding"),
        &[&auth],
        &bind.to_string(),
    )
    .await;
    assert_eq!(status, 200, "{value}");
    let (status, issued) = send(
        &c.state,
        "POST",
        &format!("{path}/desktop-binding/grant"),
        &[&auth],
        "",
    )
    .await;
    assert_eq!(status, 201, "{issued}");
    Chat {
        id,
        grant: issued["grant"].as_str().unwrap().to_owned(),
    }
}

/// Two chats bound to both synthetic desks; `PROBE` routed to Core at revision 1.
async fn fixture(v1: Option<StdArc<StdMutex<FakeV1>>>) -> Fixture {
    let mut case = case().await;
    let a = chat(&case, "chat-a", "v1-a").await;
    let b = chat(&case, "chat-b", "v1-b").await;
    if let Some(v1) = v1 {
        let url = fake_v1(v1).await;
        case.state.desktop_broker = Some(Arc::new(
            crate::desktop_broker::Broker::new(&url, V1_TOKEN.into()).unwrap(),
        ));
    }
    let routing = case.root.join("routing");
    std::fs::create_dir(&routing).unwrap();
    case.state = case
        .state
        .clone()
        .with_desk_routing(routing.join("desk-routing.json"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crate::router(case.state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut fixture = Fixture {
        case,
        addr,
        desk: fake_desk().await,
        other_desk: fake_desk().await,
        routing,
        revision: 0,
        a,
        b,
    };
    fixture.route("listed", &[PROBE], None);
    fixture
}

/// One request on its own connection: status, head and body.
async fn http(addr: SocketAddr, path: &str, headers: &[&str]) -> (u16, String, Vec<u8>) {
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n");
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), socket.read_to_end(&mut raw))
        .await
        .unwrap()
        .unwrap();
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..end]).to_string();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head, raw[end + 4..].to_vec())
}

/// A WebSocket handshake; the open connection on 101.
async fn websocket(addr: SocketAddr, path: &str, headers: &[&str]) -> (u16, TcpStream) {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nSec-WebSocket-Version: 13\r\n"
    );
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    let mut byte = [0_u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(10), socket.read(&mut byte))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(n, 0, "closed during the handshake");
        raw.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&raw).to_string();
    (head.split(' ').nth(1).unwrap().parse().unwrap(), socket)
}

async fn echoes(socket: &mut TcpStream, payload: &[u8]) -> bool {
    if socket.write_all(payload).await.is_err() {
        return false;
    }
    let mut back = vec![0_u8; payload.len()];
    matches!(
        tokio::time::timeout(Duration::from_secs(3), socket.read_exact(&mut back)).await,
        Ok(Ok(_))
    ) && back == payload
}

/// The proxy closed the connection within `within`.
async fn closed(socket: &mut TcpStream, within: Duration) -> bool {
    let mut buffer = [0_u8; 64];
    let deadline = tokio::time::Instant::now() + within;
    loop {
        match tokio::time::timeout_at(deadline, socket.read(&mut buffer)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return true,
            Ok(Ok(_)) => continue,
            Err(_) => return false,
        }
    }
}

fn view(slug: &str, rest: &str) -> String {
    format!("/api/v2/desktops/{slug}/view{rest}")
}
fn owner_cookie(case: &Case) -> String {
    format!("Cookie: orkestr_v2_session={}", case.cookie)
}

mod authorization {
    use super::*;

    #[tokio::test]
    async fn core_desk_view_admits_the_owner_and_the_lease_holder_over_http_and_websocket() {
        let f = fixture(None).await;
        let (status, granted) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201, "{granted}");
        let token = granted["fencing_token"].as_str().unwrap().to_owned();
        assert!(granted["lease"]["v1_lease_id"]
            .as_str()
            .unwrap()
            .starts_with("core:r1:"));
        assert_eq!(token.len(), 64);
        // Owner, machine bearer: the desk client page; the desk's own cookie is not passed on.
        let auth = f.case.auth();
        let (status, head, body) = http(f.addr, &view(PROBE, "/vnc.html"), &[&auth]).await;
        assert_eq!(status, 200, "{head}");
        assert_eq!(body, b"<html>synthetic desk client</html>");
        assert!(!head.to_ascii_lowercase().contains("set-cookie"));
        // The page is the default; the holder of the live lease reads it too.
        let holder = f.a.view(&token);
        let holder: Vec<&str> = holder.iter().map(String::as_str).collect();
        let (status, _, body) = http(f.addr, &view(PROBE, ""), &holder).await;
        assert_eq!(status, 200);
        assert_eq!(body, b"<html>synthetic desk client</html>");
        // Owner browser session over WebSocket, with the configured Origin.
        let cookie = owner_cookie(&f.case);
        let origin = format!("Origin: {ORIGIN}");
        let (status, mut socket) =
            websocket(f.addr, &view(PROBE, "/websockify"), &[&cookie, &origin]).await;
        assert_eq!(status, 101);
        assert!(echoes(&mut socket, b"owner-frame").await);
        // Lease holder over WebSocket.
        let (status, mut held) = websocket(f.addr, &view(PROBE, "/websockify"), &holder).await;
        assert_eq!(status, 101);
        assert!(echoes(&mut held, b"holder-frame").await);
        // Nothing that names the viewer reached the desk; the host is the desk's loopback port.
        let heads = f.desk.heads.lock().unwrap().clone();
        assert_eq!(heads.len(), 4);
        for head in &heads {
            let lower = head.to_ascii_lowercase();
            assert!(
                lower.contains(&format!("host: 127.0.0.1:{}", f.desk.port)),
                "{head}"
            );
            for secret in [
                "cookie",
                "authorization",
                "x-orkestr",
                "origin",
                &token,
                &f.a.grant,
            ] {
                assert!(
                    !lower.contains(&secret.to_ascii_lowercase()),
                    "{secret} in {head}"
                );
            }
        }
        assert!(heads[0].starts_with("GET /vnc.html HTTP/1.0"));
        assert!(heads[1].starts_with("GET /vnc.html HTTP/1.0"));
        f.case.finish().await;
    }

    #[tokio::test]
    async fn core_desk_view_refuses_every_caller_without_authority_before_the_desk() {
        let mut f = fixture(None).await;
        let (status, granted) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201);
        let token = granted["fencing_token"].as_str().unwrap().to_owned();
        let page = view(PROBE, "/vnc.html");
        let socket_path = view(PROBE, "/websockify");
        let cookie = owner_cookie(&f.case);
        let auth = f.case.auth();
        let a_holder = f.a.view(&token);
        let b_with_a_token = f.b.view(&token);
        let a_wrong_token = f.a.view(&"f".repeat(64));
        let refs = |v: &[String]| v.iter().map(|s| s.to_owned()).collect::<Vec<_>>();
        let cases: Vec<(Vec<String>, u16)> = vec![
            (vec![], 401),
            (
                vec![format!("Authorization: Bearer {}", "0".repeat(64))],
                401,
            ),
            (vec![f.a.grant()], 403),
            (refs(&a_wrong_token), 403),
            (refs(&b_with_a_token), 403),
            (
                [refs(&a_holder), vec![format!("Origin: {ORIGIN}")]].concat(),
                401,
            ),
            ([refs(&a_holder), vec![auth.clone()]].concat(), 401),
            (
                vec![cookie.clone(), "Origin: https://elsewhere.example".into()],
                403,
            ),
        ];
        for (headers, expected) in &cases {
            let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
            let (status, head, _) = http(f.addr, &page, &headers).await;
            assert_eq!(status, *expected, "HTTP {headers:?}: {head}");
            let (status, _) = websocket(f.addr, &socket_path, &headers).await;
            assert_eq!(status, *expected, "WebSocket {headers:?}");
        }
        // A browser WebSocket without its Origin is refused.
        let (status, _) = websocket(f.addr, &socket_path, &[&cookie]).await;
        assert_eq!(status, 403);
        // Not a GET, a dot segment or an encoded one.
        for path in [
            view(PROBE, "/../../etc/passwd"),
            view(PROBE, "/app/%2e%2e/secret"),
            view(PROBE, "/app%2f..%2fsecret"),
        ] {
            let (status, head, _) = http(f.addr, &path, &[&auth]).await;
            assert!(matches!(status, 400 | 404), "{path}: {head}");
        }
        let (status, _) = send(&f.case.state, "POST", &page, &[&auth], "{}").await;
        assert_eq!(status, 405);
        // A desk the switch leaves with the older runtime is not served here.
        let (status, head, _) = http(f.addr, &view(OTHER, "/vnc.html"), &[&auth]).await;
        assert_eq!(status, 404, "{head}");
        // A misconfigured switch pauses the view instead of guessing.
        std::fs::write(f.routing.join("desk-routing.json"), "{not json").unwrap();
        let (status, head, _) = http(f.addr, &page, &[&auth]).await;
        assert_eq!(status, 503, "{head}");
        assert!(head.contains("no-store"));
        f.route("listed", &[PROBE], None);
        assert_eq!(
            f.desk_requests(),
            0,
            "a refused caller never reached the desk"
        );
        let (status, _, _) = http(f.addr, &page, &[&auth]).await;
        assert_eq!(status, 200);
        f.case.finish().await;
    }

    #[tokio::test]
    async fn a_refused_caller_gets_the_same_answer_for_core_v1_and_unknown_desks() {
        let f = fixture(None).await;
        let (status, granted) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201);
        let token = granted["fencing_token"].as_str().unwrap().to_owned();
        let holder = f.a.view(&token);
        let holder: Vec<&str> = holder.iter().map(String::as_str).collect();
        let bad_bearer = format!("Authorization: Bearer {}", "0".repeat(64));
        let grant_only = f.a.grant();
        for (headers, expected) in [
            (vec![], 401),
            (vec![bad_bearer.as_str()], 401),
            (vec![grant_only.as_str()], 403),
        ] {
            for slug in [PROBE, OTHER, "never-heard-of"] {
                let (status, head, _) = http(f.addr, &view(slug, "/vnc.html"), &headers).await;
                assert_eq!(status, expected, "{slug} {headers:?}: {head}");
                let (status, _) = websocket(f.addr, &view(slug, "/websockify"), &headers).await;
                assert_eq!(status, expected, "{slug} WebSocket {headers:?}");
            }
        }
        // The holder's token opens only its own Core desk; elsewhere it is refused like any token.
        for slug in [OTHER, "never-heard-of"] {
            let (status, _, _) = http(f.addr, &view(slug, "/vnc.html"), &holder).await;
            assert_eq!(status, 403, "{slug}");
        }
        // Only an authorized caller learns that a desk is not served here.
        let auth = f.case.auth();
        for slug in [OTHER, "never-heard-of"] {
            let (status, _, _) = http(f.addr, &view(slug, "/vnc.html"), &[&auth]).await;
            assert_eq!(status, 404, "{slug}");
        }
        assert_eq!(f.desk_requests(), 0);
        f.case.finish().await;
    }

    #[tokio::test]
    async fn the_lease_check_accepts_only_a_live_core_token() {
        let f = fixture(None).await;
        let (status, granted) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201);
        let token = granted["fencing_token"].as_str().unwrap().to_owned();
        let version = granted["lease"]["fencing_version"].as_i64().unwrap();
        let check = |slug: &str, body: Value, headers: Vec<String>| {
            let state = f.case.state.clone();
            let path = format!("/api/v2/desktops/{slug}/lease-check");
            async move {
                let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
                send(&state, "POST", &path, &headers, &body.to_string()).await
            }
        };
        let (status, value) = check(
            PROBE,
            json!({"fencing_token": token, "fencing_version": version}),
            vec![],
        )
        .await;
        assert_eq!(
            (status, value["live"].as_bool()),
            (200, Some(true)),
            "{value}"
        );
        for (slug, body, headers, expected) in [
            (PROBE, json!({"fencing_token": "f".repeat(64)}), vec![], 404),
            (OTHER, json!({"fencing_token": token}), vec![], 404),
            (
                PROBE,
                json!({"fencing_token": token, "fencing_version": version + 1}),
                vec![],
                404,
            ),
            (
                PROBE,
                json!({"fencing_token": token}),
                vec![f.case.auth()],
                401,
            ),
            (
                PROBE,
                json!({"fencing_token": token}),
                vec![f.a.grant()],
                401,
            ),
            (
                PROBE,
                json!({"fencing_token": token}),
                vec![format!("Origin: {ORIGIN}")],
                403,
            ),
        ] {
            let (status, value) = check(slug, body, headers).await;
            assert_eq!(status, expected, "{value}");
        }
        assert_eq!(f.release(&f.a, PROBE, &token).await.0, 200);
        let (status, _) = check(PROBE, json!({"fencing_token": token}), vec![]).await;
        assert_eq!(status, 404);
        f.case.finish().await;
    }
}

mod lease_lifecycle {
    use super::*;

    #[tokio::test]
    async fn an_idle_core_lease_is_released_and_its_holder_refused() {
        let mut f = fixture(None).await;
        f.route("listed", &[PROBE], Some(1_000));
        let (status, granted) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201);
        let token = granted["fencing_token"].as_str().unwrap().to_owned();
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        let (status, value) = f.heartbeat(&f.a, PROBE, &token).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (409, Some("desktop_lease_lost"))
        );
        let leases = f.leases(&f.a).await;
        assert_eq!(leases[0]["state"], "lost");
        assert_eq!(leases[0]["end_reason"], "idle_released");
        // The ended lease opens nothing.
        let holder = f.a.view(&token);
        let holder: Vec<&str> = holder.iter().map(String::as_str).collect();
        let (status, _, _) = http(f.addr, &view(PROBE, "/vnc.html"), &holder).await;
        assert_eq!(status, 403);
        let (status, _) = f.release(&f.a, PROBE, &token).await;
        assert_eq!(status, 404);
        f.case.finish().await;
    }

    #[tokio::test]
    async fn a_takeover_after_idle_release_is_fenced_and_closes_the_old_view() {
        let mut f = fixture(None).await;
        f.route("listed", &[PROBE], Some(1_000));
        let (status, first) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201);
        let old = first["fencing_token"].as_str().unwrap().to_owned();
        let old_view = f.a.view(&old);
        let old_view: Vec<&str> = old_view.iter().map(String::as_str).collect();
        let (status, mut socket) = websocket(f.addr, &view(PROBE, "/websockify"), &old_view).await;
        assert_eq!(status, 101);
        // Fresh: no takeover.
        let (status, value) = f.acquire(&f.b, PROBE).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (409, Some("desktop_leased"))
        );
        assert!(echoes(&mut socket, b"before").await);
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        // Idle: the lease ends; the silent chat keeps its usual grace after a step.
        let (status, value) = f.acquire(&f.b, PROBE).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (409, Some("desk_busy")),
            "{value}"
        );
        assert!(closed(&mut socket, Duration::from_secs(3)).await);
        f.end_reservations().await;
        let (status, taken) = f.acquire(&f.b, PROBE).await;
        assert_eq!(status, 201, "{taken}");
        let new = taken["fencing_token"].as_str().unwrap().to_owned();
        assert_ne!(new, old);
        assert!(
            taken["lease"]["fencing_version"].as_i64().unwrap()
                > first["lease"]["fencing_version"].as_i64().unwrap()
        );
        // The old token is fenced off everywhere.
        let (status, _) = f.heartbeat(&f.a, PROBE, &old).await;
        assert_eq!(status, 404);
        let (status, _) = f.release(&f.a, PROBE, &old).await;
        assert_eq!(status, 404);
        let (status, _, _) = http(f.addr, &view(PROBE, "/vnc.html"), &old_view).await;
        assert_eq!(status, 403);
        let (status, _) = f.heartbeat(&f.b, PROBE, &old).await;
        assert!(matches!(status, 404 | 409));
        let new_view = f.b.view(&new);
        let new_view: Vec<&str> = new_view.iter().map(String::as_str).collect();
        let (status, _, _) = http(f.addr, &view(PROBE, "/vnc.html"), &new_view).await;
        assert_eq!(status, 200);
        f.case.finish().await;
    }

    #[tokio::test]
    async fn an_expired_core_lease_ends_frees_the_desk_and_closes_its_view() {
        let f = fixture(None).await;
        let (status, granted) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201);
        let token = granted["fencing_token"].as_str().unwrap().to_owned();
        let holder = f.a.view(&token);
        let holder: Vec<&str> = holder.iter().map(String::as_str).collect();
        let (status, mut socket) = websocket(f.addr, &view(PROBE, "/websockify"), &holder).await;
        assert_eq!(status, 101);
        // Extending moves the expiry forward.
        let (status, extended) = send(
            &f.case.state,
            "POST",
            &f.a.path(&format!("/desktops/{PROBE}/heartbeat")),
            &[&f.a.grant()],
            &json!({"fencing_token": token, "extend_ttl_ms": 3_600_000}).to_string(),
        )
        .await;
        assert_eq!(status, 200, "{extended}");
        assert!(
            extended["expires_at"].as_str().unwrap()
                > granted["lease"]["expires_at"].as_str().unwrap()
        );
        f.expire_active_leases().await;
        assert!(closed(&mut socket, Duration::from_secs(3)).await);
        let (status, _, _) = http(f.addr, &view(PROBE, "/vnc.html"), &holder).await;
        assert_eq!(status, 403);
        let (status, value) = f.heartbeat(&f.a, PROBE, &token).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (409, Some("desktop_lease_lost"))
        );
        assert_eq!(f.leases(&f.a).await[0]["end_reason"], "expired");
        f.end_reservations().await;
        let (status, value) = f.acquire(&f.b, PROBE).await;
        assert_eq!(status, 201, "{value}");
        f.case.finish().await;
    }

    #[tokio::test]
    async fn core_acquire_needs_the_older_runtime_to_hold_no_lease_on_the_desk() {
        let v1 = StdArc::new(StdMutex::new(FakeV1 {
            grants: vec![PROBE.into()],
            lease: Some((
                PROBE.into(),
                "v1-elsewhere".into(),
                "fence-v1-0000-0001".into(),
                9,
            )),
            ..Default::default()
        }));
        let f = fixture(Some(v1.clone())).await;
        let (status, value) = f.acquire(&f.a, PROBE).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (409, Some("desktop_leased_by_v1"))
        );
        assert!(f.leases(&f.a).await.is_empty());
        v1.lock().unwrap().lease = None;
        let (status, value) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201, "{value}");
        // Core issued it: V1 was asked about its lease only, never to acquire.
        assert!(!v1
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c.ends_with("/acquire")));
        // An unreachable older runtime leaves the desk unverified.
        let mut unreachable = fixture(None).await;
        unreachable.case.state.desktop_broker = Some(Arc::new(
            crate::desktop_broker::Broker::new("http://127.0.0.1:9", V1_TOKEN.into()).unwrap(),
        ));
        let (status, value) = unreachable.acquire(&unreachable.a, PROBE).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (503, Some("desktop_authority_unverified"))
        );
        unreachable.route("none", &[], None);
        f.case.finish().await;
        unreachable.case.finish().await;
    }

    #[tokio::test]
    async fn only_a_chat_bound_to_the_desk_can_release_an_idle_core_lease() {
        let mut f = fixture(None).await;
        f.route("listed", &[PROBE], Some(1_000));
        let elsewhere = chat_bound(&f.case, "chat-elsewhere", "v1-e", &[OTHER]).await;
        let (status, _) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201);
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        let (status, value) = f.acquire(&elsewhere, PROBE).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (409, Some("desktop_not_granted"))
        );
        // A's idle lease is still active: the unbound caller ended nothing.
        let leases = f.leases(&f.a).await;
        assert_eq!(leases[0]["state"], "active");
        f.case.finish().await;
    }
}

#[tokio::test]
async fn owner_links_to_a_core_desk_open_core_view_and_a_core_lease_resets_behind_core() {
    let v1 = StdArc::new(StdMutex::new(FakeV1 {
        grants: vec![PROBE.into()],
        ..Default::default()
    }));
    let f = fixture(Some(v1.clone())).await;
    let (status, granted) = f.acquire(&f.a, PROBE).await;
    assert_eq!(status, 201);
    let token = granted["fencing_token"].as_str().unwrap().to_owned();
    let auth = f.case.auth();
    v1.lock().unwrap().core_routed = vec![PROBE.into()];
    let reset = |token: String| {
        let state = f.case.state.clone();
        let path = f.a.path(&format!("/desktops/{PROBE}/reset"));
        let auth = auth.clone();
        async move {
            send(
                &state,
                "POST",
                &path,
                &[&auth],
                &json!({"fencing_token": token, "confirm": true}).to_string(),
            )
            .await
        }
    };
    // Core checks its own lease, then asks the browser engine without the token.
    let (status, value) = reset(token.clone()).await;
    assert_eq!(
        (status, value["reset"].as_bool()),
        (200, Some(true)),
        "{value}"
    );
    let bodies = v1.lock().unwrap().restart_bodies.clone();
    assert_eq!(bodies, vec![json!({"threadId": "v1-a"})]);
    // A lease past its expiry is not reset, and nothing reaches the browser engine.
    f.expire_active_leases().await;
    let (status, value) = reset(token.clone()).await;
    assert_eq!(
        (status, value["code"].as_str()),
        (409, Some("desktop_lease_lost"))
    );
    assert_eq!(v1.lock().unwrap().restart_bodies.len(), 1);
    let (status, _) = f.release(&f.a, PROBE, &token).await;
    assert_eq!(status, 200);
    f.end_reservations().await;
    let (status, value) = send(
        &f.case.state,
        "POST",
        &f.a.path(&format!("/desktops/{PROBE}/open")),
        &[&auth],
        "{}",
    )
    .await;
    assert_eq!(status, 200, "{value}");
    assert_eq!(value["url"], view_url(PROBE));
    assert_eq!(value["challenge_required"], false);
    assert!(!v1.lock().unwrap().calls.iter().any(|c| c.contains("share")));
    f.case.finish().await;
}

mod routing_changes {
    use super::*;

    #[tokio::test]
    async fn active_leases_keep_their_authority_while_the_switch_moves() {
        let v1 = StdArc::new(StdMutex::new(FakeV1 {
            grants: vec![PROBE.into(), OTHER.into()],
            ..Default::default()
        }));
        let mut f = fixture(Some(v1.clone())).await;
        f.route("listed", &[PROBE], Some(1_500));
        // A Core lease and its open view.
        let (status, granted) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201, "{granted}");
        let core_token = granted["fencing_token"].as_str().unwrap().to_owned();
        let holder = f.a.view(&core_token);
        let holder: Vec<&str> = holder.iter().map(String::as_str).collect();
        let (status, mut socket) = websocket(f.addr, &view(PROBE, "/websockify"), &holder).await;
        assert_eq!(status, 101);
        // A brokered lease on the other desk.
        let (status, brokered) = f.acquire(&f.b, OTHER).await;
        assert_eq!(status, 201, "{brokered}");
        let v1_token = brokered["fencing_token"].as_str().unwrap().to_owned();
        assert!(!brokered["lease"]["v1_lease_id"]
            .as_str()
            .unwrap()
            .starts_with("core:"));
        // Switch both ways at once: PROBE back to the older runtime, OTHER to Core (V1's guard
        // reads the same file).
        f.route("listed", &[OTHER], Some(1_500));
        v1.lock().unwrap().core_routed = vec![OTHER.into()];
        let v1_calls = v1.lock().unwrap().calls.len();
        // The view of a desk that left Core closes, the holder's included: V1 serves it again.
        assert!(closed(&mut socket, Duration::from_secs(3)).await);
        // Heartbeats within the idle window keep the Core lease past it, without asking V1.
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let (status, value) = f.heartbeat(&f.a, PROBE, &core_token).await;
            assert_eq!(status, 200, "{value}");
            assert_eq!(value["state"], "active");
        }
        assert_eq!(v1.lock().unwrap().calls.len(), v1_calls);
        // Nobody else gets the Core-held desk through the older runtime.
        let (status, value) = f.acquire(&f.b, PROBE).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (409, Some("desktop_leased"))
        );
        // The brokered lease keeps going through V1; Core does not issue a second one.
        let (status, value) = f.heartbeat(&f.b, OTHER, &v1_token).await;
        assert_eq!(status, 200, "{value}");
        assert!(v1
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c.ends_with("/heartbeat")));
        // A heartbeat that extends the brokered lease renews it at V1 with a same-thread acquire,
        // which V1's guard allows on a desk now routed to Core: the held lease survives the switch.
        let (status, value) = send(
            &f.case.state,
            "POST",
            &f.b.path(&format!("/desktops/{OTHER}/heartbeat")),
            &[&f.b.grant()],
            &json!({"fencing_token": v1_token, "extend_ttl_ms": 3_600_000}).to_string(),
        )
        .await;
        assert_eq!(
            (status, value["state"].as_str()),
            (200, Some("active")),
            "{value}"
        );
        assert!(v1
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c == &format!("POST /api/desktops/{OTHER}/acquire")));
        let (status, value) = f.acquire(&f.a, OTHER).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (409, Some("desktop_leased"))
        );
        // Released at V1, the desk is Core's to lease, with a fence past V1's.
        let (status, _) = f.release(&f.b, OTHER, &v1_token).await;
        assert_eq!(status, 200);
        f.end_reservations().await;
        let (status, value) = f.acquire(&f.a, OTHER).await;
        assert_eq!(status, 201, "{value}");
        assert!(value["lease"]["v1_lease_id"]
            .as_str()
            .unwrap()
            .starts_with("core:"));
        assert!(
            value["lease"]["fencing_version"].as_i64().unwrap()
                > brokered["lease"]["fencing_version"].as_i64().unwrap()
        );
        // The Core lease ends only when its holder releases it.
        let (status, value) = f.release(&f.a, PROBE, &core_token).await;
        assert_eq!((status, value["state"].as_str()), (200, Some("released")));
        f.case.finish().await;
    }

    #[tokio::test]
    async fn owner_views_close_when_the_desk_leaves_core_or_changes_port() {
        let mut f = fixture(None).await;
        let cookie = owner_cookie(&f.case);
        let origin = format!("Origin: {ORIGIN}");
        let auth = f.case.auth();
        let (status, mut browser) =
            websocket(f.addr, &view(PROBE, "/websockify"), &[&cookie, &origin]).await;
        assert_eq!(status, 101);
        let (status, mut machine) = websocket(f.addr, &view(PROBE, "/websockify"), &[&auth]).await;
        assert_eq!(status, 101);
        // A routing rewrite that keeps the desk on Core keeps both views.
        f.route("listed", &[PROBE], Some(900_000));
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(echoes(&mut browser, b"kept").await);
        assert!(echoes(&mut machine, b"kept").await);
        // Switch-back: both close; a new view is not served here.
        f.route("none", &[], None);
        assert!(closed(&mut browser, Duration::from_secs(3)).await);
        assert!(closed(&mut machine, Duration::from_secs(3)).await);
        let (status, _, _) = http(f.addr, &view(PROBE, "/vnc.html"), &[&auth]).await;
        assert_eq!(status, 404);
        // Back on Core but on another port (the desk moved): an open view does not follow it.
        f.route("listed", &[PROBE], None);
        let (status, mut again) = websocket(f.addr, &view(PROBE, "/websockify"), &[&auth]).await;
        assert_eq!(status, 101);
        let moved = fake_desk().await;
        f.revision += 1;
        write(
            &f.routing,
            &json!({"schema_version":1,"revision":f.revision,"core_authority":"listed",
                "desks":{PROBE:{"web_port":moved.port,"core":true}}}),
        );
        assert!(closed(&mut again, Duration::from_secs(3)).await);
        f.case.finish().await;
    }

    #[tokio::test]
    async fn a_bad_routing_file_never_fails_a_held_core_lease() {
        let f = fixture(None).await;
        let (status, granted) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201);
        let token = granted["fencing_token"].as_str().unwrap().to_owned();
        std::fs::write(f.routing.join("desk-routing.json"), "{not json").unwrap();
        let (status, value) = f.heartbeat(&f.a, PROBE, &token).await;
        assert_eq!(
            (status, value["state"].as_str()),
            (200, Some("active")),
            "{value}"
        );
        // New acquires pause instead of guessing an authority.
        let (status, value) = f.acquire(&f.b, OTHER).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (503, Some("desk_routing_invalid"))
        );
        let (status, value) = f.release(&f.a, PROBE, &token).await;
        assert_eq!((status, value["state"].as_str()), (200, Some("released")));
        f.case.finish().await;
    }

    /// A full Core period followed by a rollback: the fences listing gives Core's highest version,
    /// the host writes it as the fence floor, and the older runtime's next lease fences above it.
    /// Entering Core honours the floor the same way.
    #[tokio::test]
    async fn versions_never_go_backwards_across_a_core_period_and_its_rollback() {
        let v1 = StdArc::new(StdMutex::new(FakeV1 {
            grants: vec![PROBE.into(), OTHER.into()],
            ..Default::default()
        }));
        let mut f = fixture(Some(v1.clone())).await;
        // Before: V1 issued version 1 on the desk (and its global counter is at 1).
        f.route("none", &[], None);
        let (status, before) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201, "{before}");
        let token = before["fencing_token"].as_str().unwrap().to_owned();
        assert_eq!(f.release(&f.a, PROBE, &token).await.0, 200);
        // Enter Core with the host's floor from V1's counter elsewhere (V1 is global): 500.
        f.revision += 1;
        write(
            &f.routing,
            &json!({"schema_version":1,"revision":f.revision,"core_authority":"listed",
                "desks":{PROBE:{"web_port":f.desk.port,"core":true,"fence_floor":500},
                         OTHER:{"web_port":f.other_desk.port}}}),
        );
        v1.lock().unwrap().core_routed = vec![PROBE.into()];
        let mut highest = 0;
        for _ in 0..3 {
            f.end_reservations().await;
            let (status, lease) = f.acquire(&f.a, PROBE).await;
            assert_eq!(status, 201, "{lease}");
            let version = lease["lease"]["fencing_version"].as_i64().unwrap();
            assert!(version > 500 && version > highest);
            highest = version;
            let token = lease["fencing_token"].as_str().unwrap().to_owned();
            assert_eq!(f.release(&f.a, PROBE, &token).await.0, 200);
        }
        let auth = f.case.auth();
        let (status, fences) =
            send(&f.case.state, "GET", "/api/v2/desktop-fences", &[&auth], "").await;
        assert_eq!(status, 200, "{fences}");
        assert_eq!(fences["desks"][PROBE]["highest_fencing_version"], highest);
        assert_eq!(fences["desks"][PROBE]["core_lease_active"], false);
        let (status, _) = send(
            &f.case.state,
            "GET",
            "/api/v2/desktop-fences",
            &[&f.a.grant()],
            "",
        )
        .await;
        assert_eq!(status, 401);
        // Rollback: the host writes Core's highest as the floor for V1 (which reads the same file).
        f.revision += 1;
        write(
            &f.routing,
            &json!({"schema_version":1,"revision":f.revision,"core_authority":"none",
                "desks":{PROBE:{"web_port":f.desk.port,"fence_floor":highest},
                         OTHER:{"web_port":f.other_desk.port}}}),
        );
        {
            let mut v1 = v1.lock().unwrap();
            v1.core_routed.clear();
            v1.fence_floor = highest;
        }
        f.end_reservations().await;
        let (status, after) = f.acquire(&f.a, PROBE).await;
        assert_eq!(status, 201, "{after}");
        assert!(!after["lease"]["v1_lease_id"]
            .as_str()
            .unwrap()
            .starts_with("core:"));
        assert!(after["lease"]["fencing_version"].as_i64().unwrap() > highest);
        f.case.finish().await;
    }
}
