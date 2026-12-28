//! Pushes of the voice app against a fake Apple: synthetic addresses and keys.
use super::super::voice::tests::{call, lab, note, say, Lab};
use super::*;
use crate::mcp_oauth::bridge::tests::accept_synthetic_reply;
use axum::response::IntoResponse as _;
use ring::signature::{KeyPair as _, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
use std::sync::Mutex as Lock;

const TURN: &str = "/mcp/voice/turn";
const PUSH: &str = "/mcp/voice/push";
const TOKEN: &str = "ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12";

/// A key file as Apple gives it, whose DER repeats the curve inside, with its
/// line breaks lost.
fn key_file(home: &Path) -> Vec<u8> {
    let rng = SystemRandom::new();
    let made = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let made = made.as_ref();
    let mut der = made[..68].to_vec();
    der.extend([
        0xa0, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
    ]);
    der.extend(&made[68..]);
    der[2] = 0x93;
    (der[28], der[30]) = (0x79, 0x77);
    let edge = |word: &str| format!("-----{word} PRIVATE KEY-----");
    let key = format!("{} {} {}", edge("BEGIN"), STANDARD.encode(der), edge("END"));
    let file = json!({"key_id":"KEY1","team_id":"TEAM1","key":key});
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.join(KEY))
        .and_then(|mut out| out.write_all(file.to_string().as_bytes()))
        .unwrap();
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, made, &rng).unwrap();
    pair.public_key().as_ref().to_vec()
}

type Asked = Arc<Lock<Vec<(axum::http::request::Parts, Value)>>>;

/// An HTTP/2 server that answers every push with the status and body in `says`.
fn apple(says: Arc<Lock<(u16, &'static str)>>) -> (Connect, Asked) {
    let asked = Asked::default();
    let seen = asked.clone();
    let connect: Connect = Arc::new(move |host| {
        assert_eq!(host, "api.push.apple.com");
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (seen, says) = (seen.clone(), says.clone());
        tokio::spawn(async move {
            let answer = hyper::service::service_fn(move |request: hyper::Request<_>| {
                let (seen, says) = (seen.clone(), says.clone());
                async move {
                    let (parts, body) = request.into_parts();
                    let body = to_bytes(Body::new::<hyper::body::Incoming>(body), 4096).await;
                    let body = serde_json::from_slice(&body.unwrap()).unwrap();
                    seen.lock().unwrap().push((parts, body));
                    let (status, body) = *says.lock().unwrap();
                    let status = axum::http::StatusCode::from_u16(status).unwrap();
                    Ok::<_, std::convert::Infallible>((status, body).into_response())
                }
            });
            let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .serve_connection(TokioIo::new(theirs), answer)
                .await;
        });
        Box::pin(async { Ok(Box::new(ours) as Box<dyn Stream>) })
    });
    (connect, asked)
}

async fn register(lab: &Lab, key: &str, token: &str) -> u16 {
    register_app(lab, key, json!({"token":token})).await
}

async fn register_app(lab: &Lab, key: &str, address: Value) -> u16 {
    let request = axum::http::Request::put(PUSH)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {key}"))
        .body(Body::from(address.to_string()))
        .unwrap();
    let app = lab.app.clone();
    let answer = tower::ServiceExt::oneshot(app, request).await.unwrap();
    answer.status().as_u16()
}

/// The input of the only note.
async fn note_id(lab: &Lab) -> String {
    let mut db = super::super::voice::tests::database(lab.dir.path()).await;
    sqlx::query_scalar("SELECT id FROM messages WHERE request_key LIKE 'mcp:voice%'")
        .fetch_one(&mut db)
        .await
        .unwrap()
}

#[tokio::test]
async fn what_a_chat_answers_to_a_note_is_pushed_once_without_its_text() {
    let lab = lab(|_, _| note("c0", "Hello", "en")).await;
    let push = &lab.state.voice_push;
    push.home.set(lab.dir.path().to_owned()).unwrap();
    let public = key_file(lab.dir.path());
    let key = lab.key("Phone").await;
    assert_eq!(register(&lab, &key, "not hex").await, 400);
    assert_eq!(register(&lab, "other", TOKEN).await, 401);
    assert_eq!(register(&lab, &key, TOKEN).await, 200);
    let file = lab.dir.path().join(ADDRESSES);
    assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);

    let (_, sent) = lab.ask(&key, "q-1", "Tell Fixture hello").await;
    assert_eq!(sent["spoken"], "Sent to “Fixture”: “Hello”");
    let key_of_apple = Apple::load(lab.dir.path()).unwrap().unwrap();
    let says = Arc::new(Lock::new((503, "")));
    let (connect, asked) = apple(says.clone());
    let (store, apple) = (&lab.state.store, &key_of_apple);
    let mut waits = Waits::new();
    let now = now_ms();
    // The note has no answer yet, and the device heard that it was sent.
    round(push, store, apple, &connect, &mut waits, now + 10_000)
        .await
        .unwrap();
    assert!(asked.lock().unwrap().is_empty());
    accept_synthetic_reply(&lab.state, &lab.grant, &lab.chat, &note_id(&lab).await).await;
    round(push, store, apple, &connect, &mut waits, now)
        .await
        .unwrap();
    // Apple is busy: again later, not at once.
    round(push, store, apple, &connect, &mut waits, now + 6_000)
        .await
        .unwrap();
    *says.lock().unwrap() = (200, "");
    round(push, store, apple, &connect, &mut waits, now + 9_000)
        .await
        .unwrap();
    assert_eq!(asked.lock().unwrap().len(), 1);
    // A restart forgets the wait, but not what was taken.
    waits.clear();
    for later in [12_000, 15_000] {
        round(push, store, apple, &connect, &mut waits, now + later)
            .await
            .unwrap();
    }
    let asked = std::mem::take(&mut *asked.lock().unwrap());
    assert_eq!(asked.len(), 2);
    let (head, body) = &asked[1];
    assert_eq!(head.uri.path(), format!("/3/device/{TOKEN}"));
    let id = body["id"].as_str().unwrap();
    assert_eq!(head.headers["apns-collapse-id"], id);
    assert_eq!(head.headers["apns-topic"], "com.orkestr.hush");
    let text = body.to_string();
    assert!(!text.contains("Fixture") && !text.contains("Synthetic"));
    let signed = head.headers["authorization"].to_str().unwrap();
    let (text, signature) = signed
        .strip_prefix("bearer ")
        .unwrap()
        .rsplit_once('.')
        .unwrap();
    let signature = crate::push_vapid::b64url_decode(signature).unwrap();
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, public)
        .verify(text.as_bytes(), &signature)
        .unwrap();

    // The push names the answer; it is also the newest one.
    let turn = format!("{TURN}/{id}");
    for path in [turn.as_str(), "/mcp/voice/latest"] {
        let (status, answer) = call(&lab.app, &key, path, None).await;
        assert_eq!(status, 200);
        assert_eq!(answer["spoken"], "Fixture: Synthetic accepted reply");
        assert_eq!(answer["id"], id);
    }
    lab.disconnect().await;
    round(push, store, apple, &connect, &mut waits, now + 20_000)
        .await
        .unwrap();
    assert!(push.load().unwrap().is_empty());
}

#[tokio::test]
async fn an_answer_the_device_got_is_not_pushed_and_a_gone_address_is_forgotten() {
    let lab = lab(|_, told| {
        // The device has hung up by then.
        if told.ends_with("Slow") {
            std::thread::sleep(Duration::from_millis(400));
        }
        say("Hi.")
    })
    .await;
    let push = &lab.state.voice_push;
    push.home.set(lab.dir.path().to_owned()).unwrap();
    key_file(lab.dir.path());
    let key = lab.key("Phone").await;
    assert_eq!(register(&lab, &key, TOKEN).await, 200);
    // The same app under a new key is still one address.
    let other = lab.key("Phone").await;
    let watch = json!({"token":TOKEN,"watch":true});
    assert_eq!(register_app(&lab, &other, watch).await, 200);
    assert_eq!(push.load().unwrap().len(), 1);
    let key_of_apple = Apple::load(lab.dir.path()).unwrap().unwrap();
    let says = Arc::new(Lock::new((400, r#"{"reason":"BadDeviceToken"}"#)));
    let (connect, asked) = apple(says);
    let (store, apple) = (&lab.state.store, &key_of_apple);
    let mut waits = Waits::new();
    assert_eq!(lab.ask(&other, "q-1", "Fast").await.1["spoken"], "Hi.");
    let now = now_ms() + 10_000;
    round(push, store, apple, &connect, &mut waits, now)
        .await
        .unwrap();
    assert!(asked.lock().unwrap().is_empty());

    for id in ["q-2", "q-3"] {
        let asking = lab.ask(&other, id, "Slow");
        assert!(timeout(Duration::from_millis(200), asking).await.is_err());
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    // Two answers wait, but the address is gone after the first.
    let now = now_ms() + 10_000;
    round(push, store, apple, &connect, &mut waits, now)
        .await
        .unwrap();
    assert_eq!(asked.lock().unwrap().len(), 1);
    let head = asked.lock().unwrap().remove(0).0;
    assert_eq!(head.headers["apns-topic"], "com.orkestr.hush.watchkitapp");
    assert!(push.load().unwrap().is_empty());
}

#[tokio::test]
async fn an_old_answer_is_kept_without_a_push_and_nothing_is_done_without_an_address() {
    let lab = lab(|_, _| note("c0", "Hello", "en")).await;
    let push = &lab.state.voice_push;
    push.home.set(lab.dir.path().to_owned()).unwrap();
    key_file(lab.dir.path());
    let key = lab.key("Phone").await;
    lab.ask(&key, "q-1", "Tell Fixture hello").await;
    accept_synthetic_reply(&lab.state, &lab.grant, &lab.chat, &note_id(&lab).await).await;
    let key_of_apple = Apple::load(lab.dir.path()).unwrap().unwrap();
    let (connect, asked) = apple(Arc::new(Lock::new((200, ""))));
    let (store, apple) = (&lab.state.store, &key_of_apple);
    let mut waits = Waits::new();
    let newest = || async { call(&lab.app, &key, "/mcp/voice/latest", None).await.1 };
    // Core was down for two hours.
    let later = now_ms() + 2 * 3_600_000;
    round(push, store, apple, &connect, &mut waits, later)
        .await
        .unwrap();
    assert_eq!(newest().await["spoken"], "Sent to “Fixture”: “Hello”");
    assert_eq!(register(&lab, &key, TOKEN).await, 200);
    for later in [later, later + 10_000] {
        round(push, store, apple, &connect, &mut waits, later)
            .await
            .unwrap();
    }
    assert_eq!(
        newest().await["spoken"],
        "Fixture: Synthetic accepted reply"
    );
    assert!(asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_send_without_an_answer_ends_its_connection() {
    let home = std::env::temp_dir().join(format!("voice-push-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&home).unwrap();
    key_file(&home);
    let apple = Apple::load(&home).unwrap().unwrap();
    std::fs::remove_dir_all(home).unwrap();
    // Too small for the first write, and nobody reads.
    let (ours, mut theirs) = tokio::io::duplex(16);
    let ours = Lock::new(Some(ours));
    let connect: Connect = Arc::new(move |_| {
        let ours = ours.lock().unwrap().take().unwrap();
        Box::pin(async { Ok(Box::new(ours) as Box<dyn Stream>) })
    });
    let address = serde_json::from_value(json!({"token":TOKEN})).unwrap();
    let sending = send(&connect, &apple, &address, "a-1", 1);
    assert!(timeout(Duration::from_millis(200), sending).await.is_err());
    let mut rest = Vec::new();
    let read = tokio::io::AsyncReadExt::read_to_end(&mut theirs, &mut rest);
    timeout(Duration::from_secs(5), read)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn a_key_file_others_can_read_is_refused() {
    let home = std::env::temp_dir().join(format!("voice-push-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&home).unwrap();
    assert!(matches!(Apple::load(&home), Ok(None)));
    key_file(&home);
    assert!(matches!(Apple::load(&home), Ok(Some(_))));
    let open = std::os::unix::fs::PermissionsExt::from_mode(0o640);
    std::fs::set_permissions(home.join(KEY), open).unwrap();
    assert!(matches!(Apple::load(&home), Err("key_not_private")));
    std::fs::remove_dir_all(home).unwrap();
}
