use super::*;
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::json;

pub(in crate::capability::capability_shadow_read) fn window() -> Window {
    Window::decode(
        &serde_json::to_vec(&json!({
            "collector_uid": 2000, "start_ms": 0, "first_cursor": 7,
            "receipt_sha256": "a".repeat(64), "projection_sha256": "b".repeat(64),
            "capabilities": ["fixture.read"],
            "producer_keys": {"expected": "c".repeat(64), "legacy": "d".repeat(64),
                              "candidate": "e".repeat(64), "monitor": "f".repeat(64)}
        }))
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn rejects_mutation_and_wrong_producer_or_feed() {
    let rng = SystemRandom::new();
    let pair = || {
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap()
    };
    let producer = pair();
    let key = |holder: &Ed25519KeyPair| {
        holder
            .public_key()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let raw = b"fixture";
    let signature = producer.sign(b"orkestr-shadow-feed-v1\0monitor\0fixture");
    assert!(verify("monitor", &key(&producer), raw, signature.as_ref()).is_ok());
    assert!(verify("candidate", &key(&producer), raw, signature.as_ref()).is_err());
    assert!(verify("monitor", &key(&pair()), raw, signature.as_ref()).is_err());
    assert!(verify("monitor", &key(&producer), b"changed", signature.as_ref()).is_err());
}

#[test]
fn requires_a_matching_independent_monitor_and_closed_opaque_rows() {
    let window = window();
    let feed = |rows, next| {
        json!({
            "window_sha256": window.sha256, "hour": 0, "first_cursor": 7,
            "next_cursor": next, "rows": rows
        })
    };
    let input = "f".repeat(64);
    let expected = feed(
        json!([{"capability":"fixture.read","scope_ref":"e".repeat(64),
                                "input_ref":input,"expected_access":"denied"}]),
        8,
    );
    let side = feed(
        json!([{"cursor":7,"input_ref":input,
                           "observation":{"decision":"deny","effects":[],"alerts":[]}}]),
        8,
    );
    let monitor = feed(
        json!([{"cursor":7,"input_ref":input,"candidate_effect_attempts":0}]),
        8,
    );
    let assemble = |monitor| {
        window.assemble(
            0,
            serde_json::from_value(expected.clone()).unwrap(),
            serde_json::from_value(side.clone()).unwrap(),
            serde_json::from_value(side.clone()).unwrap(),
            serde_json::from_value(monitor).unwrap(),
        )
    };
    let page = assemble(monitor).unwrap();
    assert_eq!(page.next_cursor, 8);
    assert_eq!(page.batch.last_cursor, Some(7));
    assert!(assemble(feed(json!([]), 8)).is_err());
    assert!(assemble(feed(
        json!([{"cursor":8,"input_ref":input,"candidate_effect_attempts":0}]),
        8
    ))
    .is_err());
    let mut extra = side;
    extra["rows"][0]["observation"]["text"] = json!("private content");
    assert!(serde_json::from_value::<Feed<Observed>>(extra).is_err());
    assert!(matches!(
        window.page(Path::new("/nonexistent"), 0, 0),
        Err(EvidenceError::Pending)
    ));
    assert!(matches!(
        window.page(Path::new("/nonexistent"), 0, HOUR_MS),
        Err(EvidenceError::Pending)
    ));
    assert!(matches!(
        window.page(Path::new("/nonexistent"), 0, HOUR_MS + GRACE_MS + 1),
        Err(EvidenceError::Invalid)
    ));
}
