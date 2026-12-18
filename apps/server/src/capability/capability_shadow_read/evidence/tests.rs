use super::*;
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::json;

fn plan(start_ms: i64) -> serde_json::Value {
    json!({
        "collector_uid": 2000, "start_ms": start_ms, "first_cursor": 7,
        "receipt_sha256": "a".repeat(64), "projection_sha256": "b".repeat(64),
        "capabilities": ["fixture.read"],
        "scope_refs": ["e".repeat(64)],
        "producer_keys": {"expected": "c".repeat(64), "legacy": "d".repeat(64),
                          "candidate": "e".repeat(64), "monitor": "f".repeat(64)}
    })
}

pub(in crate::capability::capability_shadow_read) fn window(start_ms: i64) -> Window {
    Window::decode(&serde_json::to_vec(&plan(start_ms)).unwrap()).unwrap()
}

fn key_pair() -> Ed25519KeyPair {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
}

fn public_key_hex(holder: &Ed25519KeyPair) -> String {
    holder
        .public_key()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn rejects_mutation_and_wrong_producer_or_feed() {
    let producer = key_pair();
    let raw = b"fixture";
    let signature = producer.sign(b"orkestr-shadow-feed-v1\0monitor\0fixture");
    let key = public_key_hex(&producer);
    assert!(verify("monitor", &key, raw, signature.as_ref()).is_ok());
    assert!(verify("candidate", &key, raw, signature.as_ref()).is_err());
    assert!(verify(
        "monitor",
        &public_key_hex(&key_pair()),
        raw,
        signature.as_ref()
    )
    .is_err());
    assert!(verify("monitor", &key, b"changed", signature.as_ref()).is_err());
}

#[test]
fn window_requires_nonempty_unique_opaque_scope_refs() {
    let mut plan = plan(0);
    for scopes in [
        json!([]),
        json!(["e".repeat(64), "e".repeat(64)]),
        json!(["E".repeat(64)]),
        json!(["fixture-chat"]),
    ] {
        plan["scope_refs"] = scopes;
        assert!(Window::decode(&serde_json::to_vec(&plan).unwrap()).is_err());
    }
    plan.as_object_mut().unwrap().remove("scope_refs");
    assert!(Window::decode(&serde_json::to_vec(&plan).unwrap()).is_err());
}

#[test]
fn rejects_validly_signed_rows_outside_the_attested_scope() {
    let producer = key_pair();
    let key = public_key_hex(&producer);
    let approved = "e".repeat(64);
    let unapproved = "1".repeat(64);
    let mut plan = plan(0);
    plan["producer_keys"]["expected"] = json!(key);
    let window = Window::decode(&serde_json::to_vec(&plan).unwrap()).unwrap();
    plan["scope_refs"] = json!([unapproved]);
    let other_window = Window::decode(&serde_json::to_vec(&plan).unwrap()).unwrap();
    let input = "f".repeat(64);
    let feed = |rows| {
        json!({
            "window_sha256": window.sha256, "hour": 0, "first_cursor": 7,
            "next_cursor": 8, "rows": rows
        })
    };
    for (scope, admitted) in [(approved, true), (unapproved, false)] {
        let raw = serde_json::to_vec(&feed(json!([{
            "capability": "fixture.read", "scope_ref": scope,
            "input_ref": input, "expected_access": "allowed"
        }])))
        .unwrap();
        let signature =
            producer.sign(&[b"orkestr-shadow-feed-v1\0expected\0", raw.as_slice()].concat());
        let expected = window
            .decode_feed::<Expected>(0, "expected", &key, &raw, signature.as_ref())
            .unwrap();
        assert!(other_window
            .decode_feed::<Expected>(0, "expected", &key, &raw, signature.as_ref())
            .is_err());
        let empty = || serde_json::from_value(feed(json!([]))).unwrap();
        let monitor = serde_json::from_value(feed(json!([{
            "cursor": 7, "input_ref": input, "candidate_effect_attempts": 0
        }])))
        .unwrap();
        let page = window.assemble(0, expected, empty(), empty(), monitor);
        assert_eq!(page.is_ok(), admitted);
    }
}

#[test]
fn requires_a_matching_independent_monitor_and_closed_opaque_rows() {
    let window = window(0);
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
