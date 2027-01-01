//! A fake Apple: synthetic addresses and keys.
use super::*;
use axum::response::IntoResponse as _;
use ring::signature::KeyPair as _;
pub(crate) use std::sync::Mutex as Lock;
use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};

/// A key file as Apple gives it, whose DER repeats the curve inside, with its
/// line breaks lost.
pub(crate) fn key_file(home: &Path) -> Vec<u8> {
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

pub(crate) type Asked = Arc<Lock<Vec<(axum::http::request::Parts, Value)>>>;

/// An HTTP/2 server that answers every push with the status and body in `says`.
pub(crate) fn apple(says: Arc<Lock<(u16, &'static str)>>) -> (Connect, Asked) {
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
